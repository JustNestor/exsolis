//! Production-ready GLTF utilities adapted from bevy_gltf and bevy_animation.
//!
//! This module provides robust GLTF parsing, vertex attribute conversion,
//! coordinate system handling, and animation curve sampling — without any
//! Bevy ECS or renderer coupling.

pub mod animation;
pub mod convert_coordinates;
pub mod gltf_ext;
pub mod mikktspace;
pub mod vertex_attributes;

// Re-exports for convenience
pub use animation::*;
pub use convert_coordinates::*;
pub use gltf_ext::*;
pub use vertex_attributes::*;

#[cfg(test)]
mod tests;
