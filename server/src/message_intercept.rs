use rustc_hash::FxHashMap as HashMap;
use std::any::{Any, TypeId};

use bevy_app::prelude::*;
use bevy_ecs::prelude::*;
use bevy_ecs::schedule::{
    IntoScheduleConfigs, IntoSystemSet, ScheduleConfigs, ScheduleLabel, SystemSet,
};
use bevy_ecs::system::{
    IntoSystem, IsFunctionSystem, ScheduleSystem, SystemId, SystemParam, SystemParamFunction,
};

/// Server-side message contract. This is intentionally independent of Bevy's
/// `Message` trait and storage.
pub trait IMessage: Send + Sync + 'static {
    const NAME: &'static str;
}

/// Interceptor ordering. Non-final priorities run in declaration order before
/// `Final` handlers, which are default-action handlers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub enum Priority {
    First,
    Early,
    #[default]
    Normal,
    Late,
    Last,
    Final,
}

pub trait MessagePriority: Send + Sync + 'static {
    const PRIORITY: Priority;
    const FINAL_ONLY: bool = false;
}

macro_rules! define_priority_markers {
    ($(($name:ident, $priority:ident, $final_only:expr)),+ $(,)?) => {
        $(
            #[allow(dead_code)]
            #[derive(Debug, Clone, Copy, Default)]
            pub struct $name;

            impl MessagePriority for $name {
                const PRIORITY: Priority = Priority::$priority;
                const FINAL_ONLY: bool = $final_only;
            }
        )+
    };
}

define_priority_markers!(
    (First, First, false),
    (Early, Early, false),
    (Normal, Normal, false),
    (Late, Late, false),
    (Last, Last, false),
    (Final, Final, true),
);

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
    pub handler: Option<&'static str>,
    pub priority: Option<Priority>,
    pub action: &'static str,
}

#[derive(Debug, Clone, Copy)]
struct AuditActor {
    handler: &'static str,
    priority: Priority,
}

/// One intercepted message record. Holds payload, status, typed attachments,
/// and mutation audit marks. Messages remain visible with status after dispatch.
pub struct InterceptContext<M> {
    payload: M,
    status: MessageStatus,
    audit: Vec<AuditMark>,
    attachments: HashMap<TypeId, Box<dyn Any + Send + Sync>>,
    audit_actor: Option<AuditActor>,
}

impl<M> InterceptContext<M> {
    pub fn new(payload: M) -> Self {
        Self {
            payload,
            status: MessageStatus::Pass,
            audit: Vec::new(),
            attachments: HashMap::default(),
            audit_actor: None,
        }
    }

    pub fn payload(&self) -> &M {
        &self.payload
    }

    /// Explicit mutable payload access. Records an audit mark for the active
    /// interceptor, when one is set by the dispatcher.
    pub fn mutate(&mut self) -> &mut M {
        self.record_audit("mutate");
        &mut self.payload
    }

    pub fn mutate_with(&mut self, handler: &'static str, priority: Priority) -> &mut M {
        self.audit.push(AuditMark {
            handler: Some(handler),
            priority: Some(priority),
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
    pub fn set_status(&mut self, status: MessageStatus) {
        self.record_audit("set_status");
        let before = self.status;
        self.status.set(status);
        self.log_transition(before);
    }

    pub fn set_status_with(
        &mut self,
        status: MessageStatus,
        handler: &'static str,
        priority: Priority,
    ) {
        self.audit.push(AuditMark {
            handler: Some(handler),
            priority: Some(priority),
            action: "set_status",
        });
        let before = self.status;
        self.status.set(status);
        self.log_transition(before);
    }

    /// Attach a typed value (per type, overwrite allowed).
    pub fn attach<T: Any + Send + Sync>(&mut self, value: T) {
        self.record_audit("attach");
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
            handler: Some(handler),
            priority: Some(priority),
            action: "attach",
        });
        self.attachments.insert(TypeId::of::<T>(), Box::new(value));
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

    pub(crate) fn set_audit_actor(&mut self, handler: &'static str, priority: Priority) {
        self.audit_actor = Some(AuditActor { handler, priority });
    }

    pub(crate) fn clear_audit_actor(&mut self) {
        self.audit_actor = None;
    }

    fn record_audit(&mut self, action: &'static str) {
        self.audit.push(AuditMark {
            handler: self.audit_actor.map(|actor| actor.handler),
            priority: self.audit_actor.map(|actor| actor.priority),
            action,
        });
    }

    fn log_transition(&self, before: MessageStatus) {
        if before != self.status && self.status.is_terminal() {
            let actor = self.audit.last();
            bevy_log::debug!(
                "imessage status transition {:?} -> {:?} by {:?} ({:?})",
                before,
                self.status,
                actor.and_then(|mark| mark.handler),
                actor.and_then(|mark| mark.priority)
            );
        }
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

/// Messages waiting for the next dispatch point. Writes performed by a
/// dispatcher run stay here until the following dispatch.
#[derive(Resource)]
pub struct IMessageOutbox<M: IMessage> {
    pending: Vec<M>,
}

impl<M: IMessage> Default for IMessageOutbox<M> {
    fn default() -> Self {
        Self {
            pending: Vec::new(),
        }
    }
}

impl<M: IMessage> IMessageOutbox<M> {
    pub fn write(&mut self, message: M) {
        self.pending.push(message);
    }

    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }

    pub fn drain(&mut self) -> std::vec::Drain<'_, M> {
        self.pending.drain(..)
    }
}

/// Per-message-type records for the active dispatch pass.
#[derive(Resource)]
pub struct IMessageInbox<M: IMessage> {
    pub records: Vec<InterceptContext<M>>,
}

impl<M: IMessage> Default for IMessageInbox<M> {
    fn default() -> Self {
        Self {
            records: Vec::new(),
        }
    }
}

impl<M: IMessage> IMessageInbox<M> {
    pub fn begin_dispatch(&mut self, outbox: &mut IMessageOutbox<M>) {
        self.records.clear();
        self.records
            .extend(outbox.drain().map(InterceptContext::new));
    }

    pub fn iter(&self) -> impl Iterator<Item = &InterceptContext<M>> {
        self.records.iter()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut InterceptContext<M>> {
        self.records.iter_mut()
    }
}

pub struct IMessageIter<'a, M> {
    records: std::slice::IterMut<'a, InterceptContext<M>>,
    final_only: bool,
}

impl<'a, M> Iterator for IMessageIter<'a, M> {
    type Item = &'a mut InterceptContext<M>;

    fn next(&mut self) -> Option<Self::Item> {
        self.records
            .find(|record| !self.final_only || record.status().is_pass())
    }
}

#[derive(SystemParam)]
pub struct IMessageReader<'w, M: IMessage, P: MessagePriority = Final> {
    inbox: ResMut<'w, IMessageInbox<M>>,
    marker: std::marker::PhantomData<P>,
}

impl<M: IMessage, P: MessagePriority> IMessageReader<'_, M, P> {
    pub fn iter_mut(&mut self) -> IMessageIter<'_, M> {
        IMessageIter {
            records: self.inbox.records.iter_mut(),
            final_only: P::FINAL_ONLY,
        }
    }
}

impl<'a, M: IMessage, P: MessagePriority> IntoIterator for &'a mut IMessageReader<'_, M, P> {
    type Item = &'a mut InterceptContext<M>;
    type IntoIter = IMessageIter<'a, M>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

/// Marker trait implemented for system parameter tuples whose first parameter is
/// `IMessageReader<M, P>`.
///
/// This enforces the `add_imessage_system` signature contract at compile time:
/// the message reader must be the first system parameter so the dispatcher can
/// infer the message type and priority from the system signature.
pub trait IMessageSystemParams {
    type Message: IMessage;
    type Priority: MessagePriority;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub struct IMessageDispatchSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub struct IMessageFinalSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub struct IMessagePostFinalDispatchSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub struct IMessagePostFinalSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub struct IMessagePostScriptDispatchSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub struct IMessagePostScriptSet;

macro_rules! impl_imessage_system_params {
    ($($param:ident),*) => {
        impl<'w, M, P, $($param),*> IMessageSystemParams
            for (IMessageReader<'w, M, P>, $($param,)*)
        where
            M: IMessage,
            P: MessagePriority,
            $($param: SystemParam,)*
        {
            type Message = M;
            type Priority = P;
        }
    };
}

impl_imessage_system_params!();
impl_imessage_system_params!(P0);
impl_imessage_system_params!(P0, P1);
impl_imessage_system_params!(P0, P1, P2);
impl_imessage_system_params!(P0, P1, P2, P3);
impl_imessage_system_params!(P0, P1, P2, P3, P4);
impl_imessage_system_params!(P0, P1, P2, P3, P4, P5);
impl_imessage_system_params!(P0, P1, P2, P3, P4, P5, P6);
impl_imessage_system_params!(P0, P1, P2, P3, P4, P5, P6, P7);
impl_imessage_system_params!(P0, P1, P2, P3, P4, P5, P6, P7, P8);
impl_imessage_system_params!(P0, P1, P2, P3, P4, P5, P6, P7, P8, P9);
impl_imessage_system_params!(P0, P1, P2, P3, P4, P5, P6, P7, P8, P9, P10);
impl_imessage_system_params!(P0, P1, P2, P3, P4, P5, P6, P7, P8, P9, P10, P11);
impl_imessage_system_params!(P0, P1, P2, P3, P4, P5, P6, P7, P8, P9, P10, P11, P12);
impl_imessage_system_params!(P0, P1, P2, P3, P4, P5, P6, P7, P8, P9, P10, P11, P12, P13);
impl_imessage_system_params!(
    P0, P1, P2, P3, P4, P5, P6, P7, P8, P9, P10, P11, P12, P13, P14
);

#[derive(Clone, Copy)]
struct RegisteredIMessageSystem {
    name: &'static str,
    priority: Priority,
    order: usize,
    system: SystemId<(), ()>,
}

#[derive(Resource)]
pub struct IMessageDispatcher<M: IMessage> {
    systems: Vec<RegisteredIMessageSystem>,
    next_order: usize,
    dispatch_installed: bool,
    marker: std::marker::PhantomData<M>,
}

impl<M: IMessage> Default for IMessageDispatcher<M> {
    fn default() -> Self {
        Self {
            systems: Vec::new(),
            next_order: 0,
            dispatch_installed: false,
            marker: std::marker::PhantomData,
        }
    }
}

impl<M: IMessage> IMessageDispatcher<M> {
    pub fn register_system(
        &mut self,
        name: &'static str,
        priority: Priority,
        system: SystemId<(), ()>,
    ) {
        let order = self.next_order;
        self.next_order += 1;
        self.systems.push(RegisteredIMessageSystem {
            name,
            priority,
            order,
            system,
        });
        self.systems
            .sort_by_key(|system| (system.priority, system.order));
    }
}

fn dispatch_imessage<M: IMessage>(world: &mut World) {
    world.resource_scope(|world, mut outbox: Mut<IMessageOutbox<M>>| {
        world
            .resource_mut::<IMessageInbox<M>>()
            .begin_dispatch(&mut outbox);
    });

    run_imessage_systems::<M>(world, |priority| priority != Priority::Final);
}

fn dispatch_imessage_final<M: IMessage>(world: &mut World) {
    run_imessage_systems::<M>(world, |priority| priority == Priority::Final);
}

fn run_imessage_systems<M: IMessage>(world: &mut World, include: impl Fn(Priority) -> bool) {
    let systems = world.resource::<IMessageDispatcher<M>>().systems.clone();
    for registered in systems {
        if !include(registered.priority) {
            continue;
        }
        for record in world.resource_mut::<IMessageInbox<M>>().iter_mut() {
            record.set_audit_actor(registered.name, registered.priority);
        }

        let result = world.run_system(registered.system);

        for record in world.resource_mut::<IMessageInbox<M>>().iter_mut() {
            record.clear_audit_actor();
        }

        if let Err(error) = result {
            bevy_log::error!(
                "IMessage system {} failed for {}: {error:?}",
                registered.name,
                M::NAME
            );
        }
    }
}

pub trait IMessageAppExt {
    fn add_imessage<M: IMessage>(&mut self) -> IMessageBuilder<'_, M>;

    /// Register a typed IMessage system.
    ///
    /// The system's first parameter must be `IMessageReader<M, P>` (or
    /// `IMessageReader<M>` for the default `Final` priority). Message type and
    /// priority are inferred from that signature; there is no separate
    /// registration argument.
    fn add_imessage_system<F, Marker, Params>(&mut self, system: F) -> Result<&mut Self, String>
    where
        F: SystemParamFunction<Marker, In = (), Out = (), Param = Params>
            + IntoSystem<(), (), (IsFunctionSystem, Marker)>
            + 'static,
        Params: IMessageSystemParams;
}

impl IMessageAppExt for App {
    fn add_imessage<M: IMessage>(&mut self) -> IMessageBuilder<'_, M> {
        IMessageBuilder {
            app: self,
            configs: dispatch_imessage::<M>.into_configs(),
            final_configs: dispatch_imessage_final::<M>.into_configs(),
            schedule_installer: None,
            phase: IMessageDispatchPhase::default(),
            marker: std::marker::PhantomData,
        }
    }

    fn add_imessage_system<F, Marker, Params>(&mut self, system: F) -> Result<&mut Self, String>
    where
        F: SystemParamFunction<Marker, In = (), Out = (), Param = Params>
            + IntoSystem<(), (), (IsFunctionSystem, Marker)>
            + 'static,
        Params: IMessageSystemParams,
    {
        let world = self.world_mut();
        if !world.contains_resource::<IMessageDispatcher<Params::Message>>() {
            return Err(format!(
                "IMessage dispatcher for {} must be installed before registering systems",
                Params::Message::NAME
            ));
        }
        let system_id = world.register_system(system);
        world
            .resource_mut::<IMessageDispatcher<Params::Message>>()
            .register_system(
                std::any::type_name::<F>(),
                Params::Priority::PRIORITY,
                system_id,
            );
        Ok(self)
    }
}

type ScheduleInstaller<'a> = Box<
    dyn FnOnce(&mut App, ScheduleConfigs<ScheduleSystem>, ScheduleConfigs<ScheduleSystem>) + 'a,
>;

#[derive(Default)]
enum IMessageDispatchPhase {
    #[default]
    BeforeFinal,
    PostFinal,
    PostScript,
}

pub struct IMessageBuilder<'a, M: IMessage> {
    app: &'a mut App,
    configs: ScheduleConfigs<ScheduleSystem>,
    final_configs: ScheduleConfigs<ScheduleSystem>,
    schedule_installer: Option<ScheduleInstaller<'a>>,
    phase: IMessageDispatchPhase,
    marker: std::marker::PhantomData<M>,
}

impl<'a, M: IMessage> IMessageBuilder<'a, M> {
    pub fn in_schedule<S: ScheduleLabel + Clone>(mut self, schedule: S) -> Self {
        self.schedule_installer = Some(Box::new(move |app, configs, final_configs| {
            app.configure_sets(
                schedule.clone(),
                (
                    IMessageDispatchSet,
                    IMessageFinalSet,
                    IMessagePostFinalDispatchSet,
                    IMessagePostFinalSet,
                    IMessagePostScriptDispatchSet,
                    IMessagePostScriptSet,
                )
                    .chain(),
            );
            app.add_systems(schedule, (configs, final_configs));
        }));
        self
    }

    /// Run this message's dispatch after all ordinary Final handlers. Use
    /// for messages emitted by Final handlers that must still be processed
    /// during the current update.
    pub fn post_final(mut self) -> Self {
        self.phase = IMessageDispatchPhase::PostFinal;
        self
    }

    /// Run this message's dispatch after TS script requests have been
    /// applied, so their downstream engine handlers still run this update.
    pub fn post_script(mut self) -> Self {
        self.phase = IMessageDispatchPhase::PostScript;
        self
    }

    pub fn in_set<T: SystemSet + Clone>(mut self, set: T) -> Self {
        self.configs = self.configs.in_set(set.clone());
        self.final_configs = self.final_configs.in_set(set);
        self
    }

    pub fn after<T>(mut self, set: impl IntoSystemSet<T> + Clone) -> Self {
        self.configs = self.configs.after(set.clone());
        self.final_configs = self.final_configs.after(set);
        self
    }

    pub fn before<T>(mut self, set: impl IntoSystemSet<T> + Clone) -> Self {
        self.configs = self.configs.before(set.clone());
        self.final_configs = self.final_configs.before(set);
        self
    }

    pub fn build(self) -> Result<&'a mut App, &'static str> {
        let Self {
            app,
            configs,
            final_configs,
            schedule_installer,
            phase,
            ..
        } = self;
        let Some(schedule_installer) = schedule_installer else {
            return Err("IMessage dispatcher requires an explicit schedule");
        };
        init_imessage::<M>(app);
        let mut dispatcher = app.world_mut().resource_mut::<IMessageDispatcher<M>>();
        assert!(
            !dispatcher.dispatch_installed,
            "IMessage dispatcher already installed for {}",
            M::NAME
        );
        dispatcher.dispatch_installed = true;
        drop(dispatcher);
        let (configs, final_configs) = match phase {
            IMessageDispatchPhase::BeforeFinal => (
                configs.in_set(IMessageDispatchSet),
                final_configs.in_set(IMessageFinalSet),
            ),
            IMessageDispatchPhase::PostFinal => (
                configs.in_set(IMessagePostFinalDispatchSet),
                final_configs.in_set(IMessagePostFinalSet),
            ),
            IMessageDispatchPhase::PostScript => (
                configs.in_set(IMessagePostScriptDispatchSet),
                final_configs.in_set(IMessagePostScriptSet),
            ),
        };
        schedule_installer(app, configs, final_configs);
        Ok(app)
    }
}

#[derive(SystemParam)]
pub struct IMessageWriter<'w, M: IMessage> {
    outbox: ResMut<'w, IMessageOutbox<M>>,
}

impl<M: IMessage> IMessageWriter<'_, M> {
    pub fn write(&mut self, message: M) {
        self.outbox.write(message);
    }
}

pub fn init_imessage<M: IMessage>(app: &mut App) {
    app.init_resource::<IMessageOutbox<M>>();
    app.init_resource::<IMessageInbox<M>>();
    app.init_resource::<IMessageDispatcher<M>>();
}

#[cfg(test)]
mod tests {
    use super::*;
    use bevy_ecs::schedule::IntoScheduleConfigs;

    #[derive(Clone, Debug, PartialEq)]
    struct TestMsg {
        n: i32,
        name: String,
    }

    #[derive(tesjit_schema::IMessage, Clone, Debug, PartialEq)]
    struct CoreMsg(u32);

    #[derive(tesjit_schema::IMessage, Clone, Debug, PartialEq)]
    struct TailMsg(u32);

    #[derive(Resource, Default)]
    struct DispatcherOrder(Vec<&'static str>);

    #[derive(Resource, Default)]
    struct ReaderObservations {
        normal: Vec<(u32, MessageStatus)>,
        final_messages: Vec<u32>,
    }

    fn msg(n: i32) -> TestMsg {
        TestMsg {
            n,
            name: "x".into(),
        }
    }

    fn write_core_message(mut writer: IMessageWriter<CoreMsg>) {
        writer.write(CoreMsg(2));
    }

    fn write_two_core_messages(mut writer: IMessageWriter<CoreMsg>) {
        writer.write(CoreMsg(1));
        writer.write(CoreMsg(2));
    }

    fn write_tail_from_core_final(
        mut messages: IMessageReader<CoreMsg>,
        mut writer: IMessageWriter<TailMsg>,
        mut order: ResMut<DispatcherOrder>,
    ) {
        order.0.push("core-final");
        for message in &mut messages {
            writer.write(TailMsg(message.payload().0));
        }
    }

    fn record_tail_message(
        mut messages: IMessageReader<TailMsg>,
        mut order: ResMut<DispatcherOrder>,
    ) {
        for _ in &mut messages {
            order.0.push("tail-handler");
        }
    }

    fn write_tail_from_script(
        mut writer: IMessageWriter<TailMsg>,
        mut order: ResMut<DispatcherOrder>,
    ) {
        order.0.push("script-drain");
        writer.write(TailMsg(3));
    }

    fn cancel_first_core_message(mut messages: IMessageReader<CoreMsg, Early>) {
        for message in &mut messages {
            if message.payload().0 == 1 {
                message.set_status(MessageStatus::Canceled);
            }
        }
    }

    fn observe_normal_messages(
        mut messages: IMessageReader<CoreMsg, Normal>,
        mut observations: ResMut<ReaderObservations>,
    ) {
        observations.normal = messages
            .iter_mut()
            .map(|message| (message.payload().0, message.status()))
            .collect();
    }

    fn observe_final_messages(
        mut messages: IMessageReader<CoreMsg>,
        mut observations: ResMut<ReaderObservations>,
    ) {
        observations.final_messages = (&mut messages)
            .into_iter()
            .map(|message| message.payload().0)
            .collect();
    }

    fn dispatch_core_messages(
        mut outbox: ResMut<IMessageOutbox<CoreMsg>>,
        mut inbox: ResMut<IMessageInbox<CoreMsg>>,
    ) {
        inbox.begin_dispatch(&mut outbox);
    }

    fn record_early(mut order: ResMut<DispatcherOrder>) {
        order.0.push("early");
    }

    fn record_last(mut order: ResMut<DispatcherOrder>) {
        order.0.push("last");
    }

    fn record_final(mut order: ResMut<DispatcherOrder>) {
        order.0.push("final");
    }

    fn record_intermediate(mut order: ResMut<DispatcherOrder>) {
        order.0.push("intermediate");
    }

    #[test]
    fn imessage_derive_and_writer_defer_dispatch_pass_writes() {
        assert_eq!(CoreMsg::NAME, "CoreMsg");

        let mut app = App::new();
        init_imessage::<CoreMsg>(&mut app);
        app.world_mut()
            .resource_mut::<IMessageOutbox<CoreMsg>>()
            .write(CoreMsg(1));
        app.add_systems(Update, (dispatch_core_messages, write_core_message).chain());

        app.update();
        let inbox = app.world().resource::<IMessageInbox<CoreMsg>>();
        assert_eq!(inbox.records.len(), 1);
        assert_eq!(inbox.records[0].payload(), &CoreMsg(1));
        assert_eq!(
            app.world()
                .resource::<IMessageOutbox<CoreMsg>>()
                .pending_len(),
            1
        );

        app.update();
        let inbox = app.world().resource::<IMessageInbox<CoreMsg>>();
        assert_eq!(inbox.records.len(), 1);
        assert_eq!(inbox.records[0].payload(), &CoreMsg(2));
    }

    #[test]
    fn dispatcher_runs_registered_systems_in_priority_order_after_configured_system() {
        let mut app = App::new();
        app.init_resource::<DispatcherOrder>();
        app.add_systems(Update, write_core_message);
        app.add_imessage::<CoreMsg>()
            .in_schedule(Update)
            .after(write_core_message)
            .build()
            .unwrap();
        app.add_systems(
            Update,
            record_intermediate
                .after(IMessageDispatchSet)
                .before(IMessageFinalSet),
        );

        let final_system = app.world_mut().register_system(record_final);
        let last_system = app.world_mut().register_system(record_last);
        let early_system = app.world_mut().register_system(record_early);
        let mut dispatcher = app
            .world_mut()
            .resource_mut::<IMessageDispatcher<CoreMsg>>();
        dispatcher.register_system("final", Priority::Final, final_system);
        dispatcher.register_system("last", Priority::Last, last_system);
        dispatcher.register_system("early", Priority::Early, early_system);
        drop(dispatcher);

        app.update();

        assert_eq!(
            app.world().resource::<DispatcherOrder>().0.as_slice(),
            ["early", "last", "intermediate", "final"]
        );
        assert_eq!(
            app.world().resource::<IMessageInbox<CoreMsg>>().records[0].payload(),
            &CoreMsg(2)
        );
    }

    #[test]
    fn final_handler_messages_dispatch_in_post_final_phase() {
        let mut app = App::new();
        app.init_resource::<DispatcherOrder>();
        app.add_systems(Update, write_core_message);
        app.add_imessage::<CoreMsg>()
            .in_schedule(Update)
            .after(write_core_message)
            .build()
            .unwrap();
        app.add_imessage::<TailMsg>()
            .in_schedule(Update)
            .post_final()
            .build()
            .unwrap();
        app.add_imessage_system(write_tail_from_core_final).unwrap();
        app.add_imessage_system(record_tail_message).unwrap();

        app.update();

        assert_eq!(
            app.world().resource::<DispatcherOrder>().0,
            ["core-final", "tail-handler"]
        );
        assert_eq!(
            app.world().resource::<IMessageInbox<TailMsg>>().records[0].payload(),
            &TailMsg(2)
        );
    }

    #[test]
    fn script_handler_messages_dispatch_in_post_script_phase() {
        let mut app = App::new();
        app.init_resource::<DispatcherOrder>();
        app.add_systems(Update, write_tail_from_script);
        app.add_imessage::<TailMsg>()
            .in_schedule(Update)
            .post_script()
            .after(write_tail_from_script)
            .build()
            .unwrap();
        app.add_imessage_system(record_tail_message).unwrap();

        app.update();

        assert_eq!(
            app.world().resource::<DispatcherOrder>().0,
            ["script-drain", "tail-handler"]
        );
        assert_eq!(
            app.world().resource::<IMessageInbox<TailMsg>>().records[0].payload(),
            &TailMsg(3)
        );
    }

    #[test]
    fn add_imessage_system_infers_message_priority_and_final_filters_status() {
        let mut app = App::new();
        app.init_resource::<ReaderObservations>();
        app.add_systems(Update, write_two_core_messages);
        app.add_imessage::<CoreMsg>()
            .in_schedule(Update)
            .after(write_two_core_messages)
            .build()
            .unwrap();
        app.add_imessage_system(observe_final_messages).unwrap();
        app.add_imessage_system(observe_normal_messages).unwrap();
        app.add_imessage_system(cancel_first_core_message).unwrap();

        app.update();

        let observations = app.world().resource::<ReaderObservations>();
        assert_eq!(
            observations.normal,
            vec![(1, MessageStatus::Canceled), (2, MessageStatus::Pass)]
        );
        assert_eq!(observations.final_messages, vec![2]);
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
        ctx.set_status_with(MessageStatus::Handled, "h1", Priority::Normal);
        assert_eq!(ctx.status(), MessageStatus::Handled);
        // terminal: cannot go back to Pass or change to Canceled
        ctx.set_status_with(MessageStatus::Pass, "h2", Priority::Late);
        assert_eq!(ctx.status(), MessageStatus::Handled);
        ctx.set_status_with(MessageStatus::Canceled, "h2", Priority::Late);
        assert_eq!(ctx.status(), MessageStatus::Handled);

        let mut ctx2 = InterceptContext::new(msg(2));
        ctx2.set_status_with(MessageStatus::Canceled, "h1", Priority::Normal);
        assert_eq!(ctx2.status(), MessageStatus::Canceled);
        ctx2.set_status_with(MessageStatus::Handled, "h2", Priority::Late);
        assert_eq!(ctx2.status(), MessageStatus::Canceled);
    }

    #[test]
    fn mutate_records_audit_mark() {
        let mut ctx = InterceptContext::new(msg(1));
        ctx.set_audit_actor("mod_a", Priority::Early);
        {
            let p = ctx.mutate();
            p.n = 42;
            p.name = "mut".into();
        }
        assert_eq!(ctx.payload().n, 42);
        assert_eq!(ctx.payload().name, "mut");
        assert_eq!(ctx.audit().len(), 1);
        assert_eq!(ctx.audit()[0].handler, Some("mod_a"));
        assert_eq!(ctx.audit()[0].priority, Some(Priority::Early));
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
        assert_eq!(ctx.audit()[0].handler, Some("mod_b"));
    }
}
