//! The platform-neutral part of Shirox: parsing and service clients that the Apple and Android
//! apps share through UniFFI. UI, playback and storage stay native on each platform.

pub mod anilist;
pub mod hls;
pub mod library;
pub mod modules;
pub mod skips;
pub mod titles;
pub mod tracking;

uniffi::setup_scaffolding!();
