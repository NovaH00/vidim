use anyhow::{Context, bail};
use serde_json::Value;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

/// A single media stream reported by ffprobe.
#[derive(Debug, Clone)]
pub enum Stream {
    /// A video stream.
    Video {
        /// Zero-based stream index in the container.
        index: u32,
        /// Codec name (e.g. `"h264"`).
        codec: String,

        /// Display width in pixels.
        width: u32,
        /// Display height in pixels.
        height: u32,

        /// Frame rate in frames per second, when reported.
        fps: Option<f64>,
        /// Stream duration, falling back to the container duration.
        duration: Option<Duration>,
        /// Stream bitrate in bits per second.
        bitrate: Option<f64>,

        /// Pixel format name (e.g. `"yuv420p"`).
        pixel_format: Option<String>,
        /// Total frame count, when reported.
        frame_count: Option<u64>,

        /// Whether the container marks this stream as default.
        is_default: bool,
    },
    /// An audio stream.
    Audio {
        /// Zero-based stream index in the container.
        index: u32,
        /// Codec name (e.g. `"aac"`).
        codec: String,

        /// Sample rate in Hz.
        sample_rate: Option<u32>,
        /// Number of audio channels.
        channels: Option<u32>,
        /// Stream bitrate in bits per second.
        bitrate: Option<u32>,

        /// Stream duration, falling back to the container duration.
        duration: Option<Duration>,

        /// Whether the container marks this stream as default.
        is_default: bool,
    },
    /// A subtitle stream.
    Subtitle {
        /// Zero-based stream index in the container.
        index: u32,
        /// Codec name (e.g. `"subrip"`).
        codec: String,

        /// Language tag from stream metadata, if present.
        language: Option<String>,
        /// Whether the container marks this stream as default.
        is_default: bool,
    },
}

impl Stream {
    /// Parse a stream entry from `ffprobe -show_streams` JSON.
    ///
    /// `container_duration` is used as a fallback when the stream itself does
    /// not report a duration.
    pub fn from_ffprobe(v: Value, container_duration: Option<Duration>) -> anyhow::Result<Self> {
        let codec_type = v["codec_type"].as_str().context("missing codec_type")?;
        let index = v["index"].as_u64().context("missing index")? as u32;
        let codec = v["codec_name"]
            .as_str()
            .context("missing codec_name")?
            .to_string();
        let is_default = v["disposition"]["default"].as_u64() == Some(1);
        let tags = v.get("tags").and_then(Value::as_object);

        let duration = parse_secs(v["duration"].as_str())
            .or_else(|| tag_duration_secs(tags))
            .map(Duration::from_secs_f64)
            .or(container_duration);

        match codec_type {
            "video" => {
                let bitrate = parse_f64(v["bit_rate"].as_str()).or_else(|| tag_f64(tags, "BPS"));
                let frame_count = parse_u64(v["nb_frames"].as_str())
                    .or_else(|| tag_u64(tags, "NUMBER_OF_FRAMES"));

                Ok(Stream::Video {
                    index,
                    codec,
                    width: v["width"].as_u64().context("missing width")? as u32,
                    height: v["height"].as_u64().context("missing height")? as u32,
                    fps: parse_fps(v["r_frame_rate"].as_str()),
                    duration,
                    bitrate,
                    pixel_format: v["pix_fmt"].as_str().map(str::to_string),
                    frame_count,
                    is_default,
                })
            }
            "audio" => {
                let bitrate = parse_u32(v["bit_rate"].as_str())
                    .or_else(|| tag_f64(tags, "BPS").map(|bps| bps as u32));

                Ok(Stream::Audio {
                    index,
                    codec,
                    sample_rate: parse_u32(v["sample_rate"].as_str()),
                    channels: v["channels"].as_u64().map(|n| n as u32),
                    bitrate,
                    duration,
                    is_default,
                })
            }
            "subtitle" => Ok(Stream::Subtitle {
                index,
                codec,
                language: v["tags"]["language"].as_str().map(str::to_string),
                is_default,
            }),
            other => bail!("unsupported codec_type: {other}"),
        }
    }
}

fn tag_duration_secs(tags: Option<&serde_json::Map<String, Value>>) -> Option<f64> {
    let map = tags?;
    let raw = map.get("DURATION").and_then(Value::as_str).or_else(|| {
        map.iter()
            .find(|(k, _)| k.starts_with("DURATION-"))
            .and_then(|(_, v)| v.as_str())
    })?;
    parse_clock_secs(raw)
}

fn parse_clock_secs(s: &str) -> Option<f64> {
    let mut parts = s.trim().split(':');
    let h: f64 = parts.next()?.parse().ok()?;
    let m: f64 = parts.next()?.parse().ok()?;
    let sec: f64 = parts.next()?.parse().ok()?;
    Some(h * 3600.0 + m * 60.0 + sec)
}

fn tag_f64(tags: Option<&serde_json::Map<String, Value>>, key: &str) -> Option<f64> {
    parse_f64(tags?.get(key)?.as_str())
}

fn tag_u64(tags: Option<&serde_json::Map<String, Value>>, key: &str) -> Option<u64> {
    parse_u64(tags?.get(key)?.as_str())
}

fn parse_secs(s: Option<&str>) -> Option<f64> {
    parse_f64(s).filter(|n| n.is_finite() && *n >= 0.0)
}

fn parse_f64(s: Option<&str>) -> Option<f64> {
    s?.trim().parse().ok()
}

fn parse_u32(s: Option<&str>) -> Option<u32> {
    s?.trim().parse().ok()
}

fn parse_u64(s: Option<&str>) -> Option<u64> {
    s?.trim().parse().ok()
}

fn parse_fps(rate: Option<&str>) -> Option<f64> {
    let (num, den) = rate?.split_once('/')?;
    let d: f64 = den.parse().ok()?;
    (d != 0.0)
        .then(|| num.parse::<f64>().ok().map(|n| n / d))
        .flatten()
}

/// Probed metadata for a video file.
#[derive(Debug, Clone)]
pub struct Video {
    /// Path to the video file on disk.
    pub path: PathBuf,

    /// Container format name(s) as reported by ffprobe (e.g. `"matroska,webm"`).
    pub format: String,
    /// Container duration, when reported.
    pub duration: Option<Duration>,
    /// File size in bytes.
    pub bytes: u64,
    /// Overall bitrate in bits per second, when reported.
    pub bitrate: Option<u64>,

    /// All streams contained in the file.
    pub streams: Vec<Stream>,
}

impl Video {
    /// Probe the video at `video_path` with `ffprobe`.
    ///
    /// Returns an error if the file does not exist or `ffprobe` fails.
    pub fn new(video_path: impl Into<PathBuf>) -> anyhow::Result<Self> {
        let path = video_path.into();

        if !path.exists() {
            anyhow::bail!("`{}` does not exist", path.display());
        };

        let output = Command::new("ffprobe")
            .args(vec!["-v", "error"])
            .args(vec!["-show_streams", "-show_format"])
            .args(vec!["-of", "json"])
            .args(vec![&path])
            .output()?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);

            anyhow::bail!("ffprobe failed ({}): {}", output.status, stderr.trim())
        };

        let data: Value = serde_json::from_slice(&output.stdout)?;

        let raw_format = &data["format"];

        let format = raw_format["format_name"]
            .as_str()
            .unwrap_or_default()
            .to_string();

        let duration = raw_format["duration"]
            .as_str()
            .and_then(|s| s.parse::<f64>().ok())
            .map(Duration::from_secs_f64);

        let size = raw_format["size"]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0); // or std::fs::metadata(&path)?.len() as fallback

        let bitrate = raw_format["bit_rate"]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok());

        let raw_streams: Vec<Value> = data["streams"]
            .as_array()
            .expect("missing or non-array 'streams' field of ffprobe output")
            .to_vec();

        let streams: Vec<Stream> = raw_streams
            .into_iter()
            .map(|v| Stream::from_ffprobe(v, duration))
            .collect::<Result<_, _>>()?;

        Ok(Self {
            path,
            format,
            duration,
            bytes: size,
            bitrate,
            streams,
        })
    }
}
