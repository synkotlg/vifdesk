//! Coeur de Vifdesk : tout ce qui ne dépend ni du système d'exploitation ni de l'interface.

pub mod auth;
pub mod codec;
pub mod proto;
pub mod quic;

pub use quinn;
