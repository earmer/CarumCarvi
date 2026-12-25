pub mod auth;
pub mod clipboard;
pub mod config;
pub mod endpoint;
pub mod error;
pub mod framebuffer;
pub mod geometry;
#[cfg(feature = "hps")]
pub mod hps;
pub mod input;
pub mod profiles;
pub mod rfb;
pub mod session;

pub use auth::{AuthMode, Credentials};
pub use config::{load_last_endpoint, save_last_endpoint};
pub use endpoint::{DEFAULT_PORT, Endpoint};
pub use error::{Error, ErrorKind, Result};
pub use framebuffer::Framebuffer;
pub use geometry::{Extent, Rect, ViewMode, Viewport};
pub use input::{InputCommand, MacShortcut, command_tab_sequence, key_name_to_keysym};
pub use profiles::{ConnectionProfile, load_profiles, save_profiles};
pub use rfb::{CursorImage, ServerInfo};
pub use session::{
    BitratePreset, ClientCommand, SessionEvent, SessionHandle, SessionMode, SessionStats,
    format_bps,
};
#[cfg(feature = "hps")]
pub use session::BitrateSnapshot;
