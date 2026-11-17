//! [`ServerPolicy`] holds the choices where a server differs from
//! openline. [`OpenlinePolicy`] makes each choice as openline does.

mod openline;
mod server_policy;

pub use openline::OpenlinePolicy;
pub use server_policy::{ChatRooms, ServerPolicy, Silent, TakenLogin, TextLimits};
