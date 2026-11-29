//! Shared mouse and keyboard across desktops (#30, design §18.3): wire messages for `ServiceId::KVM`.
//!
//! Control messages travel as the body of a [`crate::Feature`] envelope, wrapped in [`Kvm`]. Field
//! numbers are local to this service and are the wire contract: never reuse or renumber one.
//! `proto/features/kvm.proto` lists the same schema.
//!
//! The mouse and keyboard themselves travel as remote control (`features::input`, `ServiceId::INPUT`);
//! this service only hands the pointer over. The desktop that owns the physical mouse (the sender)
//! asks the other (the host) for an activity first: shared input is a watched capability, so every
//! message it sends names that activity. When the pointer crosses an edge that the layout links to
//! the host, the sender sends [`Enter`] and then input events. The host sends [`Leave`] back when
//! its own pointer reaches the edge it was entered through, and the sender sends [`Leave`] to give
//! the pointer back at once (the return hotkey).
//!
//! Everything here is untrusted input. An edge outside the four sides is dropped, and a position is
//! clamped to the coordinate range of [`crate::features::input`].

use prost::Message;

use super::input::COORD_MAX;

/// A shared-input message.
#[derive(Clone, PartialEq, Message)]
pub struct Kvm {
    /// The message.
    #[prost(oneof = "kvm::Msg", tags = "1, 2, 3, 4")]
    pub msg: Option<kvm::Msg>,
}

/// Nested types for [`Kvm`]: `kvm::Msg` is the oneof.
#[allow(clippy::module_inception)]
pub mod kvm {
    /// One shared-input message.
    #[derive(Clone, PartialEq, prost::Oneof)]
    pub enum Msg {
        /// Sender to host: the pointer is on its way in.
        #[prost(message, tag = "1")]
        Enter(super::Enter),
        /// Either way: the pointer goes back.
        #[prost(message, tag = "2")]
        Leave(super::Leave),
        /// Sender to host: measure the round trip while the pointer is on the host (R19.6).
        #[prost(message, tag = "3")]
        Ping(super::Ping),
        /// Host to sender: the answer to a [`Ping`].
        #[prost(message, tag = "4")]
        Pong(super::Pong),
    }
}

impl From<kvm::Msg> for Kvm {
    fn from(msg: kvm::Msg) -> Self {
        Self { msg: Some(msg) }
    }
}

/// The four sides of a screen. On the wire: 0 left, 1 right, 2 top, 3 bottom.
pub const EDGES: u32 = 4;

/// The pointer enters the host's screen.
#[derive(Clone, PartialEq, Message)]
pub struct Enter {
    /// The side of the host's screen the pointer comes in at (0 left, 1 right, 2 top, 3 bottom).
    #[prost(uint32, tag = "1")]
    pub edge: u32,
    /// Where along that side, 0 to [`COORD_MAX`].
    #[prost(uint32, tag = "2")]
    pub pos: u32,
}

/// The pointer goes back to the sender.
#[derive(Clone, PartialEq, Message)]
pub struct Leave {
    /// The side of the host's screen the pointer leaves at.
    #[prost(uint32, tag = "1")]
    pub edge: u32,
    /// Where along that side, 0 to [`COORD_MAX`].
    #[prost(uint32, tag = "2")]
    pub pos: u32,
}

/// A question: answer with a [`Pong`] that has the same `id`.
#[derive(Clone, PartialEq, Message)]
pub struct Ping {
    /// Chosen by the sender.
    #[prost(uint32, tag = "1")]
    pub id: u32,
}

/// The answer to a [`Ping`].
#[derive(Clone, PartialEq, Message)]
pub struct Pong {
    /// The `id` of the [`Ping`].
    #[prost(uint32, tag = "1")]
    pub id: u32,
}

impl Enter {
    /// Clamp a message a peer sent. `false` when the edge is not one of the four.
    pub fn sanitize(&mut self) -> bool {
        self.pos = self.pos.min(COORD_MAX);
        self.edge < EDGES
    }
}

impl Leave {
    /// Clamp a message a peer sent. `false` when the edge is not one of the four.
    pub fn sanitize(&mut self) -> bool {
        self.pos = self.pos.min(COORD_MAX);
        self.edge < EDGES
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hostile_edge_or_position_is_refused_or_clamped() {
        let mut e = Enter {
            edge: 9,
            pos: u32::MAX,
        };
        assert!(!e.sanitize());
        assert_eq!(e.pos, COORD_MAX);
        let mut l = Leave { edge: 3, pos: 7 };
        assert!(l.sanitize());
        assert_eq!(l.pos, 7);
    }

    #[test]
    fn round_trip_and_garbage() {
        let m = Kvm::from(kvm::Msg::Enter(Enter { edge: 1, pos: 100 }));
        let bytes = m.encode_to_vec();
        assert_eq!(Kvm::decode(bytes.as_slice()).unwrap(), m);
        for n in 0..64u8 {
            let body: Vec<u8> = (0..n).map(|i| i.wrapping_mul(37)).collect();
            let _ = Kvm::decode(body.as_slice());
        }
    }
}
