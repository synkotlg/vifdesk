//! Coeur de Vifdesk : tout ce qui ne dépend ni du système d'exploitation ni de l'interface.

pub mod auth;
pub mod codec;
pub mod congestion;
pub mod picture;
pub mod proto;
pub mod quic;
pub mod rescue;
pub mod sound;

pub use quinn;
