//! Containers for a video input's dump: each picture as it came, with the
//! time it is presented, so a player shows a clip at the pace it was sent
//! rather than at a rate it guesses. H.264 goes in MP4, MJPEG in Matroska.
//!
//! Both are written as the pictures come, in pieces that stand alone: a
//! fragmented MP4, its movie header first and then a fragment about each
//! second; a Matroska segment of clusters about a second long. A file cut
//! short, by a crash say, plays up to its last whole piece; one finished
//! with [`Container::finish`] says its length and, for Matroska, where
//! each cluster is, for seeking.
//!
//! Written here rather than taken from a crate: the MP4 writers on
//! crates.io write the movie header last, so a file cut short doesn't
//! play, and Matroska writers are thin; FFmpeg would be a library on
//! every computer that dumps.

pub mod h264;
pub mod mkv;
pub mod mp4;

use std::io;

/// A file of pictures, each with the time it is presented.
pub trait Container {
    /// Adds a picture, `key` where it needs none before it, presented
    /// `at` nanoseconds after the first. A container that needs a key
    /// picture to start leaves out those before; whether it took it.
    fn picture(&mut self, data: &[u8], key: bool, at: i64) -> io::Result<bool>;

    /// Writes what it holds and what it says of the whole, as at the end
    /// of the clip; nothing after.
    fn finish(&mut self) -> io::Result<()>;
}

/// A piece of the file is written once it spans this long, in
/// nanoseconds: a file cut short loses no more.
pub const PIECE: i64 = 1_000_000_000;

/// The time a picture lasts where nothing after it says: a thirtieth of
/// a second.
pub const LAST_PICTURE: i64 = 33_333_333;

/// Each picture's time from those given: never before the last, so a
/// clock that stepped back makes no picture last less than nothing.
#[derive(Debug, Default)]
struct Pace {
    last: Option<i64>,
}

impl Pace {
    fn next(&mut self, at: i64) -> i64 {
        let at = self.last.map_or(at.max(0), |last| at.max(last));
        self.last = Some(at);
        at
    }
}
