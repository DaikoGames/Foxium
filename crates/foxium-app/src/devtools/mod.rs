//! G6.1: the Foxium developer tools subsystem.
//!
//! One session per browser tab. The GTK panel is the frontend: it asks its
//! session for a request, the session gives back a request number and the tag
//! that must travel with the answer, and the answer comes back to the same
//! session. A stale answer, an answer for another tab, or an unknown method is
//! dropped, never mapped onto another request.
//!
//! The engine bridge stays a thin text channel (`Inspect` in the engine
//! protocol). This module is Foxium's own layer on top of it; it is not
//! Chrome's protocol and not Servo's.
//!
//! A page cannot reach this module. The only thing a page sees is the effect of
//! a request on its own DOM.

pub mod protocol;
pub mod session;

pub use protocol::{Error, Method, PROTOCOL_VERSION};
pub use session::{Request, Session, Sessions};
