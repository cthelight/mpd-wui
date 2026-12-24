//! Request bodies for the JSON API.

use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize, Default)]
pub struct PlayReq {
    pub position: Option<u32>,
    pub id: Option<u32>,
    /// Replace the queue with the given song before playing it.
    #[serde(default)]
    pub clear: bool,
}

#[derive(Debug, Deserialize, Default)]
pub struct PauseReq {
    pub state: Option<bool>,
}

#[derive(Debug, Deserialize)]
pub struct SeekReq {
    pub time: f32,
}

#[derive(Debug, Deserialize)]
pub struct VolumeReq {
    pub value: u32,
}

#[derive(Debug, Deserialize, Default)]
pub struct OptionsReq {
    pub random: Option<bool>,
    pub repeat: Option<bool>,
    pub single: Option<bool>,
    pub consume: Option<bool>,
}

/// A queue add target. The frontend sends exactly one key per object:
/// `{"path": ...}` for files/folders, or a collection tag such as
/// `{"artist": ...}`, `{"album": ...}`, etc. An album target may carry
/// additional `artist`/`albumartist` keys to scope it to one artist's album.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum QueueTarget {
    Path {
        path: String,
    },
    /// Declared ahead of the single-tag variants on purpose: untagged
    /// deserialization ignores unknown fields, so a
    /// `{"album": ..., "artist": ...}` object would otherwise match the
    /// artist-only (or album-artist-only) variant first and silently widen
    /// to the whole artist.
    Album {
        album: String,
        /// Optional scope: only songs whose Artist also matches.
        #[serde(default)]
        artist: Option<String>,
        /// Optional scope: only songs whose AlbumArtist also matches.
        #[serde(default)]
        albumartist: Option<String>,
    },
    Artist {
        artist: String,
    },
    AlbumArtist {
        albumartist: String,
    },
    Genre {
        genre: String,
    },
    Date {
        date: String,
    },
}

/// Where added songs are placed in the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AddPosition {
    /// Right after the current song (front of the queue when nothing plays).
    AfterCurrent,
    /// At the end of the queue (default).
    #[default]
    End,
}

/// Upper bound on one `AddReq`: each target costs validate + add commands, so
/// an unbounded list is a server-side resource amplifier.
pub const MAX_TARGETS: usize = 100;

#[derive(Debug, Deserialize)]
pub struct AddReq {
    pub targets: Vec<QueueTarget>,
    #[serde(default)]
    pub play: bool,
    #[serde(default)]
    pub position: AddPosition,
}

#[derive(Debug, Deserialize)]
pub struct RemoveReq {
    pub ids: Vec<u32>,
}

#[derive(Debug, Deserialize)]
pub struct MoveReq {
    pub id: u32,
    pub to: u32,
}

/// An optional directory to limit an `update`/`rescan` to.
#[derive(Debug, Deserialize, Default)]
pub struct DbPathReq {
    pub path: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct UpdateResp {
    pub updating: u32,
}

#[derive(Debug, Serialize)]
pub struct RescanResp {
    pub scanning: u32,
}

/// Enable or disable an audio output.
#[derive(Debug, Deserialize)]
pub struct OutputReq {
    pub id: u32,
    pub enabled: bool,
}

/// Switch the client to a named partition.
#[derive(Debug, Deserialize)]
pub struct PartitionReq {
    pub name: String,
}

/// The partition list plus the client's current partition.
#[derive(Debug, Serialize)]
pub struct PartitionsResp {
    pub current: String,
    pub partitions: Vec<String>,
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn queue_target_deserializes_every_variant() {
        let cases = [
            (r#"{"path": "a/b.flac"}"#, "Path"),
            (r#"{"artist": "A"}"#, "Artist"),
            (r#"{"album": "X"}"#, "Album"),
            (r#"{"album": "X", "albumartist": "Y"}"#, "Album"),
            (r#"{"album": "X", "artist": "Y"}"#, "Album"),
            (r#"{"albumartist": "Y"}"#, "AlbumArtist"),
            (r#"{"genre": "G"}"#, "Genre"),
            (r#"{"date": "2024"}"#, "Date"),
        ];
        for (json, expected) in cases {
            let target: QueueTarget = match serde_json::from_str(json) {
                Ok(target) => target,
                Err(err) => panic!("failed to parse {json}: {err}"),
            };
            let variant = match target {
                QueueTarget::Path { .. } => "Path",
                QueueTarget::Artist { .. } => "Artist",
                QueueTarget::Album { .. } => "Album",
                QueueTarget::AlbumArtist { .. } => "AlbumArtist",
                QueueTarget::Genre { .. } => "Genre",
                QueueTarget::Date { .. } => "Date",
            };
            assert_eq!(variant, expected, "for {json}");
        }
    }

    #[test]
    fn queue_target_album_scope() {
        // Untagged enums ignore unknown fields, so variant declaration order
        // decides: an album+scope object must land on Album (scoped), not on
        // the single-tag variants — which would silently widen to the whole
        // artist.
        let scoped: QueueTarget =
            serde_json::from_str(r#"{"album": "X", "albumartist": "Y"}"#).expect("parses");
        match scoped {
            QueueTarget::Album {
                album,
                artist,
                albumartist,
            } => {
                assert_eq!(album, "X");
                assert_eq!(artist, None);
                assert_eq!(albumartist.as_deref(), Some("Y"));
            }
            other => panic!("expected scoped Album, got {other:?}"),
        }
        let scoped_artist: QueueTarget =
            serde_json::from_str(r#"{"album": "X", "artist": "Y"}"#).expect("parses");
        match scoped_artist {
            QueueTarget::Album {
                album,
                artist,
                albumartist,
            } => {
                assert_eq!(album, "X");
                assert_eq!(artist.as_deref(), Some("Y"));
                assert_eq!(albumartist, None);
            }
            other => panic!("expected artist-scoped Album, got {other:?}"),
        }
        // Album-only still parses with no scope.
        let plain: QueueTarget = serde_json::from_str(r#"{"album": "X"}"#).expect("parses");
        match plain {
            QueueTarget::Album {
                artist,
                albumartist,
                ..
            } => {
                assert_eq!(artist, None);
                assert_eq!(albumartist, None);
            }
            other => panic!("expected Album, got {other:?}"),
        }
    }
}
