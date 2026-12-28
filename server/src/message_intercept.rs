use std::any::{Any, TypeId};
use rustc_hash::FxHashMap as HashMap;
use std::sync::Arc;

use bevy_app::prelude::*;
use bevy_ecs::prelude::*;

/// Interceptor ordering. Lower/discriminant-first? Spec: (priority, mod_id, declaration_order).
/// Priority.First runs before ... before Last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Priority {
    First,
    Early,
    #[default]
    Normal,
    Late,
    Last,
}

/// Final/default-action-visible status for an intercepted message.
/// Monotonic: Pass -> Handled|Canceled only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum MessageStatus {
    #[default]
    Pass,
    Handled,
    Canceled,
}

impl MessageStatus {
    /// Monotonic transition. Once terminal, status does not change.
    pub fn set(&mut self, next: MessageStatus) {
        if *self == MessageStatus::Pass {
            *self = next;
        }
    }

    pub fn is_pass(self) -> bool {
        matches!(self, MessageStatus::Pass)
    }
    pub fn is_terminal(self) -> bool {
        !self.is_pass()
    }
}

/// Audit mark recorded when a handler mutates the message context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditMark {
    pub handler: &'static str,
    pub priority: Priority,
    pub action: &'static str,
}

/// One intercepted message record. Holds payload, status, typed attachments,
/// and mutation audit marks. Messages remain visible with status after dispatch.
pub struct InterceptContext<M> {
    payload: M,
    status: MessageStatus,
    audit: Vec<AuditMark>,
    attachments: HashMap<TypeId, Box<dyn Any + Send + Sync>>,
}

impl<M> InterceptContext<M> {
    pub fn new(payload: M) -> Self {
        Self {
            payload,
            status: MessageStatus::Pass,
            audit: Vec::new(),
            attachments: HashMap::default(),
        }
    }

    pub fn payload(&self) -> &M {
        &self.payload
    }

    /// Explicit mutable payload access. Records an audit mark.
    pub fn mutate(&mut self, handler: &'static str, priority: Priority) -> &mut M {
        self.audit.push(AuditMark {
            handler,
            priority,
            action: "mutate",
        });
        &mut self.payload
    }

    /// Explicit mutable payload access without recording (used by engine/default
    /// setup in tests if needed). Prefer `mutate` for interceptors.
    pub fn payload_mut_untracked(&mut self) -> &mut M {
        &mut self.payload
    }

    pub fn status(&self) -> MessageStatus {
        self.status
    }

    /// Monotonic status transition. Records an audit mark.
    pub fn set_status(
        &mut self,
        status: MessageStatus,
        handler: &'static str,
        priority: Priority,
    ) {
        self.audit.push(AuditMark {
            handler,
            priority,
            action: "set_status",
        });
        self.status.set(status);
    }

    /// Attach a typed value (per type, overwrite allowed).
    pub fn attach<T: Any + Send + Sync>(&mut self, value: T) {
        self.attachments.insert(TypeId::of::<T>(), Box::new(value));
    }

    /// Attach a typed value and record an audit mark.
    pub fn attach_marked<T: Any + Send + Sync>(
        &mut self,
        value: T,
        handler: &'static str,
        priority: Priority,
    ) {
        self.audit.push(AuditMark {
            handler,
            priority,
            action: "attach",
        });
        self.attach(value);
    }

    pub fn get<T: Any + Send + Sync>(&self) -> Option<&T> {
        self.attachments
            .get(&TypeId::of::<T>())
            .and_then(|v| v.downcast_ref::<T>())
    }

    pub fn has<T: Any + Send + Sync>(&self) -> bool {
        self.attachments.contains_key(&TypeId::of::<T>())
    }

    pub fn audit(&self) -> &[AuditMark] {
        &self.audit
    }
}

impl<M: std::fmt::Debug> std::fmt::Debug for InterceptContext<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InterceptContext")
            .field("payload", &self.payload)
            .field("status", &self.status)
            .field("audit", &self.audit)
            .field("attachments", &self.attachments.len())
            .finish()
    }
}

type HandlerFn<M> = Arc<dyn Fn(&mut InterceptContext<M>) + Send + Sync>;

#[derive(Clone)]
pub struct RegisteredHandler<M> {
    pub name: &'static str,
    pub priority: Priority,
    pub order: usize,
    pub handler: HandlerFn<M>,
}

impl<M> std::fmt::Debug for RegisteredHandler<M> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegisteredHandler")
            .field("name", &self.name)
            .field("priority", &self.priority)
            .field("order", &self.order)
            .finish()
    }
}

/// Registry of intercept handlers for a message type. Rust-side registration
/// mechanism (tests / future TS bridge).
#[derive(Resource)]
pub struct InterceptHandlers<M: Send + Sync + 'static> {
    handlers: Vec<RegisteredHandler<M>>,
    next_order: usize,
}

impl<M: Send + Sync + 'static> Default for InterceptHandlers<M> {
    fn default() -> Self {
        Self {
            handlers: Vec::new(),
            next_order: 0,
        }
    }
}

impl<M: Send + Sync + 'static> InterceptHandlers<M> {
    pub fn register(
        &mut self,
        name: &'static str,
        priority: Priority,
        handler: impl Fn(&mut InterceptContext<M>) + Send + Sync + 'static,
    ) {
        let order = self.next_order;
        self.next_order += 1;
        self.handlers.push(RegisteredHandler {
            name,
            priority,
            order,
            handler: Arc::new(handler),
        });
        // Deterministic: (priority, declaration_order). mod_id not present in
        // this Rust-side slice; declaration order stands in.
        self.handlers
            .sort_by_key(|h| (h.priority, h.order));
    }

    pub fn is_empty(&self) -> bool {
        self.handlers.is_empty()
    }

    pub fn handlers(&self) -> &[RegisteredHandler<M>] {
        &self.handlers
    }

    /// Run intercept phase over all records in priority/declaration order.
    pub fn run(&self, records: &mut [InterceptContext<M>]) {
        for handler in &self.handlers {
            for record in records.iter_mut() {
                (handler.handler)(record);
            }
        }
    }
}

/// Per-frame inbox of intercepted messages. Messages remain visible with status.
/// Cleared at the start of each dispatch (frame).
#[derive(Resource)]
pub struct InterceptInbox<M: Send + Sync + 'static> {
    pub records: Vec<InterceptContext<M>>,
}

impl<M: Send + Sync + 'static> Default for InterceptInbox<M> {
    fn default() -> Self {
        Self {
            records: Vec::new(),
        }
    }
}

impl<M: Send + Sync + 'static> InterceptInbox<M> {
    pub fn clear(&mut self) {
        self.records.clear();
    }

    pub fn iter(&self) -> impl Iterator<Item = &InterceptContext<M>> {
        self.records.iter()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut InterceptContext<M>> {
        self.records.iter_mut()
    }
}


/// Drain raw Bevy messages (Clone) into inbox and run intercept handlers.
pub fn intercept_phase_clone<M: Message + Clone + Send + Sync + 'static>(
    mut reader: MessageReader<M>,
    handlers: Option<Res<InterceptHandlers<M>>>,
    mut inbox: ResMut<InterceptInbox<M>>,
) {
    inbox.clear();
    inbox.records.extend(reader.read().cloned().map(InterceptContext::new));
    if let Some(handlers) = handlers {
        if !handlers.is_empty() {
            handlers.run(&mut inbox.records);
        }
    }
}

/// Helper to install generic intercept resources for a message type.
/// The actual phase system and default handler are wired by the caller (so the
/// default handler can have its specific system params).
pub fn init_intercept<M: Message + Send + Sync + 'static>(app: &mut App) {
    app.init_resource::<InterceptHandlers<M>>();
    app.init_resource::<InterceptInbox<M>>();
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy_ecs::message::Messages;

    #[derive(Message, Clone, Debug, PartialEq)]
    struct TestMsg {
        n: i32,
        name: String,
    }

    fn msg(n: i32) -> TestMsg {
        TestMsg { n, name: "x".into() }
    }

    #[test]
    fn default_status_is_pass() {
        let ctx = InterceptContext::new(msg(1));
        assert_eq!(ctx.status(), MessageStatus::Pass);
        assert!(ctx.status().is_pass());
    }

    #[test]
    fn status_transition_is_monotonic() {
        let mut ctx = InterceptContext::new(msg(1));
        ctx.set_status(MessageStatus::Handled, "h1", Priority::Normal);
        assert_eq!(ctx.status(), MessageStatus::Handled);
        // terminal: cannot go back to Pass or change to Canceled
        ctx.set_status(MessageStatus::Pass, "h2", Priority::Late);
        assert_eq!(ctx.status(), MessageStatus::Handled);
        ctx.set_status(MessageStatus::Canceled, "h2", Priority::Late);
        assert_eq!(ctx.status(), MessageStatus::Handled);

        let mut ctx2 = InterceptContext::new(msg(2));
        ctx2.set_status(MessageStatus::Canceled, "h1", Priority::Normal);
        assert_eq!(ctx2.status(), MessageStatus::Canceled);
        ctx2.set_status(MessageStatus::Handled, "h2", Priority::Late);
        assert_eq!(ctx2.status(), MessageStatus::Canceled);
    }

    #[test]
    fn mutate_records_audit_mark() {
        let mut ctx = InterceptContext::new(msg(1));
        {
            let p = ctx.mutate("mod_a", Priority::Early);
            p.n = 42;
            p.name = "mut".into();
        }
        assert_eq!(ctx.payload().n, 42);
        assert_eq!(ctx.payload().name, "mut");
        assert_eq!(ctx.audit().len(), 1);
        assert_eq!(ctx.audit()[0].handler, "mod_a");
        assert_eq!(ctx.audit()[0].priority, Priority::Early);
        assert_eq!(ctx.audit()[0].action, "mutate");
    }

    #[test]
    fn typed_attachments() {
        #[derive(Debug, PartialEq)]
        struct Tool(u32);
        #[derive(Debug, PartialEq)]
        struct Note(&'static str);

        let mut ctx = InterceptContext::new(msg(1));
        assert!(!ctx.has::<Tool>());
        assert_eq!(ctx.get::<Tool>(), None);
        ctx.attach(Tool(7));
        assert!(ctx.has::<Tool>());
        assert_eq!(ctx.get::<Tool>(), Some(&Tool(7)));
        // overwrite same type
        ctx.attach(Tool(9));
        assert_eq!(ctx.get::<Tool>(), Some(&Tool(9)));
        // different type independent
        ctx.attach(Note("hi"));
        assert_eq!(ctx.get::<Note>(), Some(&Note("hi")));
        assert_eq!(ctx.get::<Tool>(), Some(&Tool(9)));
    }

    #[test]
    fn attach_marked_records_audit() {
        #[derive(Debug)]
        struct Tag(u8);
        let mut ctx = InterceptContext::new(msg(1));
        ctx.attach_marked(Tag(1), "mod_b", Priority::Late);
        assert!(ctx.has::<Tag>());
        assert_eq!(ctx.audit().len(), 1);
        assert_eq!(ctx.audit()[0].action, "attach");
        assert_eq!(ctx.audit()[0].handler, "mod_b");
    }

    #[test]
    fn handlers_run_in_priority_then_declaration_order() {
        let mut reg: InterceptHandlers<TestMsg> = InterceptHandlers::default();
        let order: Arc<std::sync::Mutex<Vec<&'static str>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));

        let o = order.clone();
        reg.register("late", Priority::Late, move |_ctx| {
            o.lock().unwrap().push("late");
        });
        let o = order.clone();
        reg.register("first", Priority::First, move |_ctx| {
            o.lock().unwrap().push("first");
        });
        let o = order.clone();
        reg.register("normal_a", Priority::Normal, move |_ctx| {
            o.lock().unwrap().push("normal_a");
        });
        let o = order.clone();
        reg.register("normal_b", Priority::Normal, move |_ctx| {
            o.lock().unwrap().push("normal_b");
        });
        let o = order.clone();
        reg.register("early", Priority::Early, move |_ctx| {
            o.lock().unwrap().push("early");
        });

        let mut records = vec![InterceptContext::new(msg(1))];
        reg.run(&mut records);
        assert_eq!(
            *order.lock().unwrap(),
            vec!["first", "early", "normal_a", "normal_b", "late"]
        );
    }

    #[test]
    fn handled_or_canceled_is_observable_and_skips_default() {
        let mut reg: InterceptHandlers<TestMsg> = InterceptHandlers::default();
        reg.register("blocker", Priority::Early, |ctx| {
            if ctx.payload().n == 1 {
                ctx.set_status(MessageStatus::Handled, "blocker", Priority::Early);
            } else if ctx.payload().n == 2 {
                ctx.set_status(MessageStatus::Canceled, "blocker", Priority::Early);
            }
        });

        let mut records = vec![
            InterceptContext::new(msg(1)),
            InterceptContext::new(msg(2)),
            InterceptContext::new(msg(3)),
        ];
        reg.run(&mut records);

        // All messages remain visible.
        assert_eq!(records.len(), 3);
        assert_eq!(records[0].payload().n, 1);
        assert_eq!(records[0].status(), MessageStatus::Handled);
        assert_eq!(records[1].payload().n, 2);
        assert_eq!(records[1].status(), MessageStatus::Canceled);
        assert_eq!(records[2].payload().n, 3);
        assert_eq!(records[2].status(), MessageStatus::Pass);

        // Simulated default action: only Pass.
        let mut defaulted = Vec::new();
        for r in &records {
            if r.status().is_pass() {
                defaulted.push(r.payload().n);
            }
        }
        assert_eq!(defaulted, vec![3]);
    }

    #[test]
    fn no_interceptors_leaves_default_path() {
        let reg: InterceptHandlers<TestMsg> = InterceptHandlers::default();
        let mut records = vec![InterceptContext::new(msg(5))];
        reg.run(&mut records);
        assert_eq!(records[0].status(), MessageStatus::Pass);
        assert_eq!(records[0].payload().n, 5);
        assert!(records[0].audit().is_empty());
    }

    #[test]
    fn bevy_intercept_phase_drains_and_dispatches() {
        let mut app = App::new();
        app.add_plugins(bevy_internal::MinimalPlugins);
        app.add_message::<TestMsg>();
        init_intercept::<TestMsg>(&mut app);
        app.add_systems(
            Update,
            (
                intercept_phase_clone::<TestMsg>,
                |inbox: Res<InterceptInbox<TestMsg>>, mut out: Local<Vec<(i32, MessageStatus)>>| {
                    out.clear();
                    out.extend(inbox.iter().map(|r| (r.payload().n, r.status())));
                },
            )
                .chain(),
        );

        // register handler that cancels n==2
        app.world_mut()
            .resource_mut::<InterceptHandlers<TestMsg>>()
            .register("cancel_2", Priority::Normal, |ctx| {
                if ctx.payload().n == 2 {
                    ctx.set_status(MessageStatus::Canceled, "cancel_2", Priority::Normal);
                }
            });

        // send messages
        {
            let mut w = app.world_mut().resource_mut::<Messages<TestMsg>>();
            w.write(msg(1));
            w.write(msg(2));
        }
        app.update();

        let inbox = app.world().resource::<InterceptInbox<TestMsg>>();
        let seen: Vec<(i32, MessageStatus)> =
            inbox.iter().map(|r| (r.payload().n, r.status())).collect();
        assert_eq!(
            seen,
            vec![(1, MessageStatus::Pass), (2, MessageStatus::Canceled)]
        );
    }
}
