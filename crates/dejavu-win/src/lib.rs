//! Windows capture, encode, audio, remux and buffer APIs.

pub mod audio;
pub mod buffer;
pub mod com;
pub mod display;
pub mod dll;
pub mod engine;
pub mod frames;
pub mod gameinfo;
pub mod idle_sense;
pub mod imaging;
pub mod io_priority;
pub mod mf;
pub mod native;
pub mod nvenc;
pub mod paths;
pub mod player;
pub mod policy;
pub mod recovery;
pub mod remux;
pub mod sessions;
pub mod shellops;
pub mod svt;
pub mod swap;
#[doc(hidden)]
pub mod testutil;
#[doc(hidden)]
pub mod testutil_hdr;
pub mod thumbs;
pub mod transcode;
pub mod verify;
pub mod worker;
