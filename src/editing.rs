use std::fmt;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use anyhow::{Context, anyhow, bail};

use crate::{Stream, Video};

/// A half-open interval on the *source* timeline, `[start, end)`.
///
/// Both fields are points measured from the start of the source video
/// (source t = 0). A valid range satisfies `start < end`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TimeRange {
    /// Start of the range (point A) on the source timeline.
    pub start: Duration,
    /// End of the range (point B) on the source timeline, exclusive.
    pub end: Duration,
}

impl TimeRange {
    pub const fn new(start: Duration, end: Duration) -> Self {
        Self { start, end }
    }

    /// Length of the range, or zero if `start >= end`.
    pub fn duration(self) -> Duration {
        self.end.saturating_sub(self.start)
    }

    /// Returns `true` if the range has no duration (`start >= end`).
    pub fn is_empty(self) -> bool {
        self.start >= self.end
    }

    /// Returns `true` if the two half-open ranges share any source time.
    pub fn overlaps(self, other: Self) -> bool {
        self.start < other.end && other.start < self.end
    }
}

/// One local edit on the source video: `kind` applied from point A (`start`)
/// to point B (`end`) on the source timeline.
///
/// Every edit, including `Cut`, `Crop`, `Resize`, `Speed`, and `Volume`, is
/// scoped to a source range; there is no "global" or whole-video form.
///
/// `StagedVideo` treats operations as an overlay on the source timeline.
/// Different kinds may overlap freely and are resolved per source interval.
/// When operations of the same kind overlap, the last one added wins over
/// the overlapped part.
#[derive(Debug, Clone, PartialEq)]
pub struct EditOp {
    /// Source range `[start, end)` the edit applies to.
    pub range: TimeRange,
    /// What the edit does over `range`.
    pub kind: EditKind,
}

impl EditOp {
    /// Create a local edit applying `kind` over `range` on the source timeline.
    pub const fn new(range: TimeRange, kind: EditKind) -> Self {
        Self { range, kind }
    }

    /// Checks intrinsic values and source-relative bounds.
    fn validate(&self, source: &Video) -> Result<(), EditError> {
        check_range(self.range)?;

        match &self.kind {
            EditKind::Cut => {}
            EditKind::Resize { width, height } => {
                check_dimensions("Resize", *width, *height)?;
            }
            EditKind::Crop {
                x,
                y,
                width,
                height,
            } => {
                check_dimensions("Crop", *width, *height)?;
                if let Some((source_width, source_height)) = source_dimensions(source) {
                    let fits = match (x.checked_add(*width), y.checked_add(*height)) {
                        (Some(right), Some(bottom)) => {
                            right <= source_width && bottom <= source_height
                        }
                        _ => false,
                    };
                    if !fits {
                        return Err(EditError::CropOutOfBounds {
                            x: *x,
                            y: *y,
                            width: *width,
                            height: *height,
                            source_width,
                            source_height,
                        });
                    }
                }
            }
            EditKind::Speed { factor } => check_speed(*factor)?,
            EditKind::Volume { gain_db } => check_volume(*gain_db)?,
        }

        if let Some(source_duration) = source.duration {
            if self.range.end > source_duration {
                return Err(EditError::RangeOutOfBounds {
                    end: self.range.end,
                    source_duration,
                });
            }
        }

        Ok(())
    }
}

/// The action performed by an [`EditOp`] over its source range.
///
/// Variants carry only the parameters needed for that action; the source
/// range itself lives on [`EditOp::range`], so every edit is local.
#[derive(Debug, Clone, PartialEq)]
pub enum EditKind {
    /// Delete the source span `[range.start, range.end)`.
    Cut,
    /// Resize the frame over the range.
    Resize {
        /// Target frame width in pixels (must be non-zero).
        width: u32,
        /// Target frame height in pixels (must be non-zero).
        height: u32,
    },
    /// Crop the frame to `(x, y, width, height)` over the range.
    /// For example, the top-right 100x100 square is `x = source_width - 100`,
    /// `y = 0`, `width = 100`, `height = 100`.
    Crop {
        /// Left edge of the crop rectangle in source pixels.
        x: u32,
        /// Top edge of the crop rectangle in source pixels.
        y: u32,
        /// Width of the crop rectangle in pixels (must be non-zero).
        width: u32,
        /// Height of the crop rectangle in pixels (must be non-zero).
        height: u32,
    },
    /// Play the range at `factor` speed (`2.0` = twice as fast).
    Speed {
        /// Speed multiplier (must be finite and positive).
        factor: f64,
    },
    /// Adjust audio gain (in dB) over the range.
    Volume {
        /// Gain adjustment in decibels (e.g. `-6.0` halves amplitude).
        gain_db: f64,
    },
}

impl EditKind {
    pub fn get_label(&self) -> &'static str {
        match self {
            EditKind::Cut => "Cut",
            EditKind::Resize { .. } => "Resize",
            EditKind::Crop { .. } => "Crop",
            EditKind::Speed { .. } => "Speed",
            EditKind::Volume { .. } => "Volume",
        }
    }
}

fn check_range(range: TimeRange) -> Result<(), EditError> {
    if range.is_empty() {
        return Err(EditError::InvalidRange {
            start: range.start,
            end: range.end,
        });
    }
    Ok(())
}

fn check_dimensions(kind: &'static str, width: u32, height: u32) -> Result<(), EditError> {
    if width == 0 || height == 0 {
        return Err(EditError::InvalidDimension { kind });
    }
    Ok(())
}

fn check_speed(factor: f64) -> Result<(), EditError> {
    if !factor.is_finite() || factor <= 0.0 {
        return Err(EditError::InvalidSpeed { factor });
    }
    Ok(())
}

fn check_volume(gain_db: f64) -> Result<(), EditError> {
    if !gain_db.is_finite() {
        return Err(EditError::InvalidVolume { gain_db });
    }
    Ok(())
}

/// Errors produced while validating or compiling edits.
#[derive(Debug, Clone, PartialEq)]
pub enum EditError {
    /// A range does not satisfy `start < end`.
    InvalidRange {
        /// Range start point.
        start: Duration,
        /// Range end point.
        end: Duration,
    },
    /// A range ends past the known source duration.
    RangeOutOfBounds {
        /// End point of the offending range.
        end: Duration,
        /// Duration of the source video.
        source_duration: Duration,
    },
    /// A resize or crop has a zero width or height.
    InvalidDimension {
        /// Name of the offending edit kind.
        kind: &'static str,
    },
    /// A crop rectangle does not fit inside the source frame.
    CropOutOfBounds {
        /// Left edge of the crop rectangle.
        x: u32,
        /// Top edge of the crop rectangle.
        y: u32,
        /// Width of the crop rectangle.
        width: u32,
        /// Height of the crop rectangle.
        height: u32,
        /// Width of the source video frame.
        source_width: u32,
        /// Height of the source video frame.
        source_height: u32,
    },
    /// A speed factor is not finite or not positive.
    InvalidSpeed {
        /// The rejected speed factor.
        factor: f64,
    },
    /// A volume gain is not finite.
    InvalidVolume {
        /// The rejected gain in decibels.
        gain_db: f64,
    },
    /// Every source interval was removed by cuts, leaving nothing to export.
    EmptyOutput,
    /// The source duration is unknown, so the timeline cannot be compiled.
    UnknownSourceDuration,
    /// The source has no video stream to edit.
    MissingVideoStream,
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EditError::InvalidRange { start, end } => {
                write!(
                    f,
                    "invalid time range: start {start:?} must be before end {end:?}"
                )
            }
            EditError::RangeOutOfBounds {
                end,
                source_duration,
            } => write!(
                f,
                "range ends at {end:?}, past the source duration {source_duration:?}"
            ),
            EditError::InvalidDimension { kind } => {
                write!(f, "{kind} dimensions must be non-zero")
            }
            EditError::CropOutOfBounds {
                x,
                y,
                width,
                height,
                source_width,
                source_height,
            } => write!(
                f,
                "crop ({x}, {y}, {width}x{height}) does not fit in {source_width}x{source_height}"
            ),
            EditError::InvalidSpeed { factor } => {
                write!(f, "speed factor must be finite and positive, got {factor}")
            }
            EditError::InvalidVolume { gain_db } => {
                write!(f, "volume gain_db must be finite, got {gain_db}")
            }
            EditError::EmptyOutput => {
                write!(
                    f,
                    "edits remove every part of the source, leaving no output"
                )
            }
            EditError::UnknownSourceDuration => {
                write!(f, "source duration is unknown")
            }
            EditError::MissingVideoStream => {
                write!(f, "source has no video stream")
            }
        }
    }
}

impl std::error::Error for EditError {}

/// Encoding options for a render pass. Edit semantics stay in `EditOp`;
/// encoder/quality choices live here.
#[derive(Debug, Clone, PartialEq)]
pub struct RenderOptions {
    /// Constant Rate Factor for video encoding (lower is higher quality).
    pub video_crf: u8,
    /// Encoder preset name (e.g. `"medium"`, `"veryfast"`).
    pub preset: String,
    /// If set, downscale the output so its height does not exceed this value.
    pub max_height: Option<u32>,
    /// Target audio bitrate in kbps, or `None` to leave audio unchanged.
    pub audio_bitrate_kbps: Option<u32>,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            video_crf: 20,
            preset: "medium".into(),
            max_height: None,
            audio_bitrate_kbps: Some(160),
        }
    }
}

impl RenderOptions {
    /// Low-quality options for `StagedVideo::render_proxy`.
    pub fn preview(max_height: u32) -> Self {
        Self {
            video_crf: 30,
            preset: "veryfast".into(),
            max_height: Some(max_height),
            audio_bitrate_kbps: Some(96),
        }
    }
}

/// Result of compiling the staged operations into a single ffmpeg pass.
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledEdit {
    /// The complete `-filter_complex` graph for the single ffmpeg pass.
    pub filtergraph: String,
    /// Expected duration of the resulting video, when known.
    pub output_duration: Option<Duration>,
}

/// Progress reported while exporting the edited video.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExportProgress {
    /// Current output timestamp reported by ffmpeg.
    pub out_time: Duration,
    /// Total expected output duration, when known.
    pub total: Option<Duration>,
    /// Completion percentage, when the total duration is known.
    pub percent: Option<f64>,
    /// Current encoded frame number, when reported.
    pub frame: Option<u64>,
}

/// A cached low-resolution proxy of the source video for fast previews.
#[derive(Debug, Clone, PartialEq)]
pub struct SourceProxy {
    /// Path to the cached proxy video file.
    pub path: PathBuf,
    /// Width of the proxy in pixels.
    pub width: u32,
    /// Height of the proxy in pixels.
    pub height: u32,
    /// Maximum height requested when the proxy was generated.
    pub max_height: u32,
}

/// One surviving stretch of source content mapped onto the output timeline.
#[derive(Debug, Clone, PartialEq)]
pub struct TimelineSegment {
    /// Source range this segment is taken from.
    pub source: TimeRange,
    /// Output range this segment produces.
    pub output: TimeRange,
    /// Playback speed factor applied to this segment.
    pub speed: f64,
}

/// Mapping between output time and source time for the staged edits.
#[derive(Debug, Clone, PartialEq)]
pub struct Timeline {
    /// Surviving segments in output order.
    pub segments: Vec<TimelineSegment>,
    /// Total output duration.
    pub duration: Duration,
}

impl Timeline {
    /// Map an output timestamp to the corresponding source timestamp,
    /// accounting for cuts and speed changes.
    pub fn source_time_at(&self, output_time: Duration) -> Option<Duration> {
        for segment in &self.segments {
            if segment.output.start <= output_time && output_time < segment.output.end {
                let into = output_time - segment.output.start;
                let source = segment.source.start
                    + Duration::from_secs_f64(into.as_secs_f64() * segment.speed);
                return Some(source.min(segment.source.end));
            }
        }
        None
    }
}

/// A compiled proxy-based preview plan for an output-time window.
#[derive(Debug, Clone, PartialEq)]
pub struct PreviewPlan {
    /// Filtergraph from the proxy input to `[vout]` / `[aout]`.
    pub filtergraph: String,
    /// Source-time seek offset to apply before reading the proxy input.
    pub seek: Duration,
    /// Duration of the requested output window.
    pub duration: Duration,
    /// Whether the source has an audio stream.
    pub has_audio: bool,
}

/// A source video plus a set of validated local edits to render from it.
///
/// Edits are stored as an unordered overlay on the source timeline; call
/// [`StagedVideo::with_op`] to add them, then [`StagedVideo::compile`],
/// [`StagedVideo::export`], or [`StagedVideo::render_proxy`] to render.
#[derive(Debug, Clone)]
pub struct StagedVideo {
    source: Video,
    /// Unordered local edits on the source timeline; all ranges are source time.
    ops: Vec<EditOp>,
}

impl StagedVideo {
    /// Create a staged video with no edits yet.
    pub fn new(source: Video) -> Self {
        Self {
            source,
            ops: Vec::new(),
        }
    }

    /// The underlying source video.
    pub fn source(&self) -> &Video {
        &self.source
    }

    /// The edits added so far.
    pub fn ops(&self) -> &[EditOp] {
        &self.ops
    }

    /// Validate against the source and append an edit.
    ///
    /// Ranges must lie within the source duration (when known) and satisfy
    /// `start < end`. Different edit kinds may overlap; overlapping edits of
    /// the same kind resolve last-write-wins (the latest added wins).
    pub fn with_op(mut self, op: EditOp) -> Result<Self, EditError> {
        op.validate(&self.source)?;
        self.ops.push(op);
        Ok(self)
    }

    /// Returns (creating if needed) a cached low-resolution proxy of the
    /// source video for fast preview rendering.
    pub fn ensure_source_proxy(
        &self,
        cache_dir: impl AsRef<Path>,
        max_height: u32,
    ) -> anyhow::Result<SourceProxy> {
        let cache_dir = cache_dir.as_ref();
        fs::create_dir_all(cache_dir)?;
        let proxy_path = source_proxy_cache_path(&self.source, cache_dir, max_height)?;

        if proxy_path
            .metadata()
            .map(|meta| meta.len() > 0)
            .unwrap_or(false)
        {
            let info = Video::new(&proxy_path)?;
            let (width, height) = source_dimensions(&info).ok_or(EditError::MissingVideoStream)?;
            return Ok(SourceProxy {
                path: proxy_path,
                width,
                height,
                max_height,
            });
        }

        let (source_width, source_height) =
            source_dimensions(&self.source).ok_or(EditError::MissingVideoStream)?;
        if source_width == 0 || source_height == 0 {
            return Err(EditError::InvalidDimension { kind: "Source" }.into());
        }
        let target_height = if max_height < 2 { 2 } else { max_height & !1 };
        let mut vf = format!("scale=-2:{target_height}");
        if source_fps(&self.source)
            .map(|fps| fps > 30.0)
            .unwrap_or(false)
        {
            vf.push_str(",fps=30");
        }

        let has_audio = source_has_audio(&self.source);
        let temp_path = proxy_path.with_extension("tmp.mp4");
        let mut cmd = Command::new("ffmpeg");
        cmd.arg("-y")
            .arg("-i")
            .arg(&self.source.path)
            .arg("-map")
            .arg("0:v:0");
        if has_audio {
            cmd.arg("-map").arg("0:a:0");
        }
        cmd.arg("-vf")
            .arg(&vf)
            .arg("-c:v")
            .arg("libx264")
            .arg("-preset")
            .arg("ultrafast")
            .arg("-crf")
            .arg("24")
            .arg("-pix_fmt")
            .arg("yuv420p")
            .arg("-g")
            .arg("30")
            .arg("-keyint_min")
            .arg("30")
            .arg("-sc_threshold")
            .arg("0");
        if has_audio {
            cmd.arg("-c:a").arg("aac").arg("-b:a").arg("64k");
        }
        cmd.arg("-movflags").arg("+faststart").arg(&temp_path);

        if let Err(err) = run_ffmpeg(cmd, "source proxy") {
            let _ = fs::remove_file(&temp_path);
            return Err(err);
        }
        fs::rename(&temp_path, &proxy_path)
            .with_context(|| format!("failed to move proxy into {}", proxy_path.display()))?;

        let info = Video::new(&proxy_path)?;
        let (width, height) = source_dimensions(&info).ok_or(EditError::MissingVideoStream)?;
        Ok(SourceProxy {
            path: proxy_path,
            width,
            height,
            max_height,
        })
    }

    /// Build the output-to-source timeline map for the staged edits.
    pub fn timeline(&self) -> Result<Timeline, EditError> {
        let (_, segments) = self.build_segments()?;
        let mut output_start = Duration::ZERO;
        let mut out_segments = Vec::with_capacity(segments.len());
        for segment in segments {
            let output_duration = Duration::from_secs_f64(
                (segment.end - segment.start).as_secs_f64() / segment.active.speed,
            );
            let output_end = output_start + output_duration;
            out_segments.push(TimelineSegment {
                source: TimeRange::new(segment.start, segment.end),
                output: TimeRange::new(output_start, output_end),
                speed: segment.active.speed,
            });
            output_start = output_end;
        }
        Ok(Timeline {
            segments: out_segments,
            duration: output_start,
        })
    }

    /// Extract a preview frame at an **output** timestamp using the cached
    /// source proxy. Applies geometry edits active at the mapped source time.
    pub fn preview_frame(
        &self,
        output_time: Duration,
        out_folder: impl AsRef<Path>,
        proxy: &SourceProxy,
    ) -> anyhow::Result<PathBuf> {
        let timeline = self.timeline()?;
        let source_time = timeline
            .source_time_at(output_time)
            .ok_or_else(|| anyhow!("output time {output_time:?} is outside the edited timeline"))?;

        let out_folder = out_folder.as_ref();
        fs::create_dir_all(out_folder)?;
        let path = out_folder.join(format!(
            "{}_preview_frame_{}.png",
            source_stem(&self.source),
            output_time.as_millis()
        ));

        let (source_width, source_height) =
            source_dimensions(&self.source).ok_or(EditError::MissingVideoStream)?;
        let active = scale_active_edits(
            self.active_edits_at(source_time),
            source_width,
            source_height,
            proxy.width,
            proxy.height,
        );
        let mut filters = Vec::new();
        if let Some((x, y, width, height)) = active.crop {
            filters.push(format!("crop={width}:{height}:{x}:{y}"));
        }
        if let Some((width, height)) = active.resize {
            filters.push(format!("scale={width}:{height}"));
        }

        let mut cmd = Command::new("ffmpeg");
        cmd.arg("-y")
            .arg("-ss")
            .arg(secs(source_time))
            .arg("-i")
            .arg(&proxy.path);
        if !filters.is_empty() {
            cmd.arg("-vf").arg(filters.join(","));
        }
        cmd.arg("-frames:v")
            .arg("1")
            .arg("-update")
            .arg("1")
            .arg(&path);
        run_ffmpeg(cmd, "preview frame")?;
        Ok(path)
    }

    /// Build a preview plan for an output-time window using the cached proxy.
    pub fn preview_plan(
        &self,
        output_range: TimeRange,
        proxy: &SourceProxy,
    ) -> anyhow::Result<PreviewPlan> {
        let timeline = self.timeline()?;
        if output_range.is_empty() {
            bail!("preview window has no duration");
        }
        if output_range.start >= timeline.duration {
            bail!(
                "preview window starts at {:?}, past the edited duration {:?}",
                output_range.start,
                timeline.duration
            );
        }
        let window_start = output_range.start;
        let window_end = output_range.end.min(timeline.duration);
        if window_start >= window_end {
            bail!("preview window has no overlap with edited timeline");
        }

        let (source_width, source_height) =
            source_dimensions(&self.source).ok_or(EditError::MissingVideoStream)?;
        let mut pieces = Vec::new();
        for segment in &timeline.segments {
            if segment.output.end <= window_start || segment.output.start >= window_end {
                continue;
            }
            let overlap_start = segment.output.start.max(window_start);
            let overlap_end = segment.output.end.min(window_end);
            if overlap_start >= overlap_end {
                continue;
            }
            let into_start = (overlap_start - segment.output.start).as_secs_f64();
            let into_end = (overlap_end - segment.output.start).as_secs_f64();
            let source_start =
                segment.source.start + Duration::from_secs_f64(into_start * segment.speed);
            let mut source_end =
                segment.source.start + Duration::from_secs_f64(into_end * segment.speed);
            source_end = source_end.min(segment.source.end);
            if source_start >= source_end {
                continue;
            }
            let active = scale_active_edits(
                self.active_edits_at(source_start),
                source_width,
                source_height,
                proxy.width,
                proxy.height,
            );
            pieces.push(Segment {
                start: source_start,
                end: source_end,
                active,
            });
        }
        if pieces.is_empty() {
            bail!("preview window contains no source content");
        }

        // Seek the proxy input to the first needed source time and shift piece
        // timestamps to be relative to that seek.
        let seek = pieces.first().map(|piece| piece.start).unwrap_or_default();
        if !seek.is_zero() {
            for piece in &mut pieces {
                piece.start = piece.start.saturating_sub(seek);
                piece.end = piece.end.saturating_sub(seek);
            }
        }

        let (_, full_segments) = self.build_segments()?;
        let (target_source_width, target_source_height) =
            self.compute_target_dimensions(&full_segments, source_width, source_height);
        let scale_x = proxy.width as f64 / source_width.max(1) as f64;
        let scale_y = proxy.height as f64 / source_height.max(1) as f64;
        let target_width = (((target_source_width as f64 * scale_x).round() as u32) & !1).max(2);
        let target_height = (((target_source_height as f64 * scale_y).round() as u32) & !1).max(2);
        let has_audio = source_has_audio(&self.source);

        let graph = build_filtergraph(
            &pieces,
            &GraphConfig {
                source_width: proxy.width,
                source_height: proxy.height,
                has_audio,
                target_width,
                target_height,
                max_height: Some(proxy.max_height),
            },
        );

        Ok(PreviewPlan {
            filtergraph: graph,
            seek,
            duration: window_end - window_start,
            has_audio,
        })
    }

    /// Render only an output-time window (e.g. around the playhead) using the
    /// cached source proxy. Much faster than `render_proxy` for previews.
    pub fn render_preview_window(
        &self,
        output_range: TimeRange,
        out_folder: impl AsRef<Path>,
        proxy: &SourceProxy,
    ) -> anyhow::Result<PathBuf> {
        let plan = self.preview_plan(output_range, proxy)?;
        let out_folder = out_folder.as_ref();
        fs::create_dir_all(out_folder)?;
        let window_start = output_range.start;
        let window_end = output_range.end.min(self.timeline()?.duration);
        let path = out_folder.join(format!(
            "{}_preview_{}_{}.mp4",
            source_stem(&self.source),
            window_start.as_millis(),
            window_end.as_millis()
        ));

        let opts = RenderOptions {
            video_crf: 30,
            preset: "ultrafast".into(),
            max_height: Some(proxy.max_height),
            audio_bitrate_kbps: Some(64),
        };
        let mut cmd = Command::new("ffmpeg");
        cmd.arg("-y");
        if !plan.seek.is_zero() {
            cmd.arg("-ss").arg(secs(plan.seek));
        }
        cmd.arg("-i")
            .arg(&proxy.path)
            .arg("-filter_complex")
            .arg(&plan.filtergraph)
            .arg("-map")
            .arg("[vout]");
        if plan.has_audio {
            cmd.arg("-map").arg("[aout]");
        }
        cmd.arg("-t").arg(secs(plan.duration));
        append_encode_args(&mut cmd, &opts, plan.has_audio);
        cmd.arg(&path);
        run_ffmpeg(cmd, "preview window")?;
        Ok(path)
    }

    /// Compile the staged edits into a single ffmpeg filtergraph.
    ///
    /// Pure and ffmpeg-free so it can be unit tested.
    ///
    /// Example: source 30s, `Cut 0..5`, `Speed 2x over 0..20`,
    /// `Crop top-right 100x100 over 15..30`, `Cut 20..30`.
    /// Overlapping edits of the same kind resolve last-write-wins per source
    /// interval; different kinds overlap and combine.
    ///
    /// Algorithm:
    ///
    /// 1. Collect boundary points: source start (0), source end, and every
    ///    edit range's `start` and `end`.
    /// 2. Sort/dedupe into elementary source intervals.
    /// 3. For each interval, gather active edits (Cut, Resize, Crop, Speed,
    ///    Volume) — at most one effective value per kind.
    /// 4. Drop intervals covered by `Cut`; if none remain, return
    ///    `EditError::EmptyOutput`. For the rest emit `trim`/`atrim` +
    ///    `crop`/`scale` + `setpts`/`asetpts` (and `atempo`) + `volume`, then
    ///    `concat` the surviving intervals in source order.
    pub fn compile(&self, opts: &RenderOptions) -> Result<CompiledEdit, EditError> {
        let (_, segments) = self.build_segments()?;
        let (source_width, source_height) =
            source_dimensions(&self.source).ok_or(EditError::MissingVideoStream)?;
        let has_audio = source_has_audio(&self.source);
        let (target_width, target_height) =
            self.compute_target_dimensions(&segments, source_width, source_height);

        let graph = build_filtergraph(
            &segments,
            &GraphConfig {
                source_width,
                source_height,
                has_audio,
                target_width,
                target_height,
                max_height: opts.max_height,
            },
        );
        let output_duration_secs: f64 = segments
            .iter()
            .map(|segment| (segment.end - segment.start).as_secs_f64() / segment.active.speed)
            .sum();

        Ok(CompiledEdit {
            filtergraph: graph,
            output_duration: Some(Duration::from_secs_f64(output_duration_secs)),
        })
    }

    fn build_segments(&self) -> Result<(Duration, Vec<Segment>), EditError> {
        let source_duration = self
            .source
            .duration
            .ok_or(EditError::UnknownSourceDuration)?;
        let mut boundaries = vec![Duration::ZERO, source_duration];
        for op in &self.ops {
            boundaries.push(op.range.start);
            boundaries.push(op.range.end);
        }
        boundaries.sort();
        boundaries.dedup();

        let mut segments = Vec::new();
        for pair in boundaries.windows(2) {
            let (start, end) = (pair[0], pair[1]);
            if start >= end {
                continue;
            }
            let active = self.active_edits_at(start);
            if active.cut {
                continue;
            }
            segments.push(Segment { start, end, active });
        }
        if segments.is_empty() {
            return Err(EditError::EmptyOutput);
        }
        Ok((source_duration, segments))
    }

    fn active_edits_at(&self, at: Duration) -> ActiveEdits {
        let mut active = ActiveEdits {
            speed: 1.0,
            volume_db: 0.0,
            ..ActiveEdits::default()
        };
        for op in &self.ops {
            if op.range.start <= at && at < op.range.end {
                match op.kind {
                    EditKind::Cut => active.cut = true,
                    EditKind::Crop {
                        x,
                        y,
                        width,
                        height,
                    } => active.crop = Some((x, y, width, height)),
                    EditKind::Resize { width, height } => {
                        active.resize = Some((width, height));
                    }
                    EditKind::Speed { factor } => active.speed = factor,
                    EditKind::Volume { gain_db } => active.volume_db = gain_db,
                }
            }
        }
        active
    }

    fn compute_target_dimensions(
        &self,
        segments: &[Segment],
        source_width: u32,
        source_height: u32,
    ) -> (u32, u32) {
        let kept_start = segments.first().map(|s| s.start).unwrap_or_default();
        let kept_end = segments.last().map(|s| s.end).unwrap_or_default();
        let covers_kept = |op: &EditOp| op.range.start <= kept_start && op.range.end >= kept_end;

        let mut target_width = source_width;
        let mut target_height = source_height;
        if let Some((width, height)) = self.ops.iter().find_map(|op| {
            if !covers_kept(op) {
                return None;
            }
            match op.kind {
                EditKind::Crop { width, height, .. } => Some((width, height)),
                _ => None,
            }
        }) {
            target_width = width;
            target_height = height;
        }
        if let Some((width, height)) = self.ops.iter().find_map(|op| {
            if !covers_kept(op) {
                return None;
            }
            match op.kind {
                EditKind::Resize { width, height } => Some((width, height)),
                _ => None,
            }
        }) {
            target_width = width;
            target_height = height;
        }
        (target_width, target_height)
    }

    /// Render a low-quality preview video inside `out_folder` (max height
    /// limited to `max_height`). Returns the created preview path.
    pub fn render_proxy(
        &self,
        out_folder: impl AsRef<Path>,
        max_height: u32,
    ) -> anyhow::Result<PathBuf> {
        let out_folder = out_folder.as_ref();
        fs::create_dir_all(out_folder)?;
        let path = out_folder.join(format!(
            "{}_proxy_{max_height}.mp4",
            source_stem(&self.source)
        ));
        let opts = RenderOptions::preview(max_height);
        self.render_to(&path, &opts)?;
        Ok(path)
    }

    /// Extract the frame at source timestamp `at` (offset from source t = 0),
    /// applying the visual edits (`Crop`, `Resize`) active at `at`.
    /// Timing and audio edits (`Cut`, `Speed`, `Volume`) do not affect which
    /// frame is extracted. Returns the created image path.
    pub fn frame_at(&self, at: Duration, out_folder: impl AsRef<Path>) -> anyhow::Result<PathBuf> {
        let out_folder = out_folder.as_ref();
        fs::create_dir_all(out_folder)?;
        let path = out_folder.join(format!(
            "{}_frame_{}.png",
            source_stem(&self.source),
            at.as_millis()
        ));

        let filters = self.visual_filters_at(at);
        let mut cmd = Command::new("ffmpeg");
        cmd.arg("-y")
            .arg("-i")
            .arg(&self.source.path)
            .arg("-ss")
            .arg(secs(at));
        if !filters.is_empty() {
            cmd.arg("-vf").arg(filters.join(","));
        }
        cmd.arg("-frames:v")
            .arg("1")
            .arg("-update")
            .arg("1")
            .arg(&path);
        run_ffmpeg(cmd, "frame extraction")?;
        Ok(path)
    }

    /// Export the edited video to `out`.
    pub fn export(&self, out: impl AsRef<Path>) -> anyhow::Result<()> {
        self.export_with_progress(out, |_| {})
    }

    /// Export the edited video to `out`, calling `on_progress` as ffmpeg
    /// reports progress.
    pub fn export_with_progress<F>(
        &self,
        out: impl AsRef<Path>,
        mut on_progress: F,
    ) -> anyhow::Result<()>
    where
        F: FnMut(ExportProgress),
    {
        self.render_to_with_progress(
            out.as_ref(),
            &RenderOptions::default(),
            Some(&mut on_progress),
        )
    }

    fn render_to(&self, out: &Path, opts: &RenderOptions) -> anyhow::Result<()> {
        self.render_to_with_progress(out, opts, None)
    }

    fn render_to_with_progress(
        &self,
        out: &Path,
        opts: &RenderOptions,
        mut on_progress: Option<&mut dyn FnMut(ExportProgress)>,
    ) -> anyhow::Result<()> {
        let compiled = self.compile(opts)?;
        let has_audio = source_has_audio(&self.source);
        let total = compiled.output_duration;

        let mut cmd = Command::new("ffmpeg");
        cmd.arg("-y")
            .arg("-i")
            .arg(&self.source.path)
            .arg("-filter_complex")
            .arg(&compiled.filtergraph)
            .arg("-map")
            .arg("[vout]");
        if has_audio {
            cmd.arg("-map").arg("[aout]");
        }
        append_encode_args(&mut cmd, opts, has_audio);
        cmd.arg("-progress")
            .arg("pipe:1")
            .arg("-nostats")
            .arg(out)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .with_context(|| "failed to run ffmpeg for render")?;
        let stderr = child.stderr.take();
        let stderr_thread = thread::spawn(move || {
            let mut text = String::new();
            if let Some(mut stderr) = stderr {
                let _ = stderr.read_to_string(&mut text);
            }
            text
        });
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("ffmpeg render produced no stdout pipe"))?;
        let mut frame: Option<u64> = None;
        let mut last_out_time = Duration::ZERO;
        for line in BufReader::new(stdout).lines() {
            let line = line?;
            if let Some(value) = line.strip_prefix("frame=") {
                frame = value.trim().parse().ok();
            } else if let Some(value) = line
                .strip_prefix("out_time_us=")
                .or_else(|| line.strip_prefix("out_time_ms="))
            {
                if let Ok(micros) = value.trim().parse::<i64>() {
                    if micros >= 0 {
                        last_out_time = Duration::from_micros(micros as u64);
                        let percent = total.and_then(|total| {
                            if total.is_zero() {
                                None
                            } else {
                                Some(
                                    (last_out_time.as_secs_f64() / total.as_secs_f64() * 100.0)
                                        .clamp(0.0, 100.0),
                                )
                            }
                        });
                        if let Some(callback) = on_progress.as_deref_mut() {
                            callback(ExportProgress {
                                out_time: last_out_time,
                                total,
                                percent,
                                frame,
                            });
                        }
                    }
                }
            }
        }
        let status = child.wait()?;
        let stderr = stderr_thread.join().unwrap_or_default();
        if !status.success() {
            bail!("ffmpeg render failed ({}):\n{}", status, stderr.trim());
        }
        if let Some(callback) = on_progress.as_deref_mut() {
            callback(ExportProgress {
                out_time: total.unwrap_or(last_out_time),
                total,
                percent: Some(100.0),
                frame,
            });
        }
        Ok(())
    }

    fn visual_filters_at(&self, at: Duration) -> Vec<String> {
        let mut crop = None;
        let mut resize = None;
        for op in &self.ops {
            if op.range.start <= at && at < op.range.end {
                match op.kind {
                    EditKind::Crop {
                        x,
                        y,
                        width,
                        height,
                    } => crop = Some(format!("crop={width}:{height}:{x}:{y}")),
                    EditKind::Resize { width, height } => {
                        resize = Some(format!("scale={width}:{height}"));
                    }
                    _ => {}
                }
            }
        }
        let mut filters = Vec::new();
        if let Some(crop) = crop {
            filters.push(crop);
        }
        if let Some(resize) = resize {
            filters.push(resize);
        }
        filters
    }
}

#[derive(Debug, Default, Clone)]
struct ActiveEdits {
    cut: bool,
    crop: Option<(u32, u32, u32, u32)>,
    resize: Option<(u32, u32)>,
    speed: f64,
    volume_db: f64,
}

struct Segment {
    start: Duration,
    end: Duration,
    active: ActiveEdits,
}

struct GraphConfig {
    source_width: u32,
    source_height: u32,
    has_audio: bool,
    target_width: u32,
    target_height: u32,
    max_height: Option<u32>,
}

fn build_filtergraph(segments: &[Segment], cfg: &GraphConfig) -> String {
    let count = segments.len();
    let scale_for_preview = cfg
        .max_height
        .filter(|max_h| *max_h > 0 && cfg.target_height > *max_h);
    let video_out_label = if scale_for_preview.is_some() {
        "vout_pre"
    } else {
        "vout"
    };

    let mut graph = String::new();
    if count > 1 {
        let video_inputs: String = (0..count).map(|i| format!("[vin{i}]")).collect();
        graph.push_str(&format!("[0:v:0]split={count}{video_inputs};\n"));
        if cfg.has_audio {
            let audio_inputs: String = (0..count).map(|i| format!("[ain{i}]")).collect();
            graph.push_str(&format!("[0:a:0]asplit={count}{audio_inputs};\n"));
        }
    }

    for (i, segment) in segments.iter().enumerate() {
        let in_video = if count > 1 {
            format!("[vin{i}]")
        } else {
            "[0:v:0]".to_string()
        };
        let out_video = if count > 1 {
            format!("v{i}")
        } else {
            video_out_label.to_string()
        };

        let mut chain = format!(
            "{in_video}trim=start={}:end={},setpts=PTS-STARTPTS",
            secs(segment.start),
            secs(segment.end)
        );

        let mut seg_width = cfg.source_width;
        let mut seg_height = cfg.source_height;

        if let Some((x, y, width, height)) = segment.active.crop {
            chain.push_str(&format!(",crop={width}:{height}:{x}:{y}"));
            seg_width = width;
            seg_height = height;
        }
        if let Some((width, height)) = segment.active.resize {
            chain.push_str(&format!(",scale={width}:{height}"));
            seg_width = width;
            seg_height = height;
        }
        if (segment.active.speed - 1.0).abs() > f64::EPSILON {
            chain.push_str(&format!(",setpts=PTS/{}", segment.active.speed));
        }
        if seg_width != cfg.target_width || seg_height != cfg.target_height {
            chain.push_str(&format!(
                ",scale={}:{}:force_original_aspect_ratio=decrease,pad={}:{}:(ow-iw)/2:(oh-ih)/2:color=black",
                cfg.target_width, cfg.target_height, cfg.target_width, cfg.target_height
            ));
        }
        chain.push_str(",setsar=1");
        graph.push_str(&format!("{chain}[{out_video}];\n"));

        if cfg.has_audio {
            let in_audio = if count > 1 {
                format!("[ain{i}]")
            } else {
                "[0:a:0]".to_string()
            };
            let out_audio = if count > 1 {
                format!("a{i}")
            } else {
                "aout".to_string()
            };
            let mut ach = format!(
                "{in_audio}atrim=start={}:end={},asetpts=PTS-STARTPTS",
                secs(segment.start),
                secs(segment.end)
            );
            if (segment.active.speed - 1.0).abs() > f64::EPSILON {
                for tempo in atempo_chain(segment.active.speed) {
                    ach.push_str(&format!(",atempo={tempo}"));
                }
            }
            if segment.active.volume_db.abs() > f64::EPSILON {
                ach.push_str(&format!(",volume={}dB", segment.active.volume_db));
            }
            graph.push_str(&format!("{ach}[{out_audio}];\n"));
        }
    }

    if count > 1 {
        let mut concat_inputs = String::new();
        for i in 0..count {
            concat_inputs.push_str(&format!("[v{i}]"));
            if cfg.has_audio {
                concat_inputs.push_str(&format!("[a{i}]"));
            }
        }
        if cfg.has_audio {
            graph.push_str(&format!(
                "{concat_inputs}concat=n={count}:v=1:a=1[{video_out_label}][aout];\n"
            ));
        } else {
            graph.push_str(&format!(
                "{concat_inputs}concat=n={count}:v=1:a=0[{video_out_label}];\n"
            ));
        }
    }

    if let Some(max_height) = scale_for_preview {
        graph.push_str(&format!(
            "[{video_out_label}]scale=-2:{max_height}[vout];\n"
        ));
    }

    graph
}

fn scale_active_edits(
    active: ActiveEdits,
    source_width: u32,
    source_height: u32,
    target_width: u32,
    target_height: u32,
) -> ActiveEdits {
    let sx = target_width as f64 / source_width.max(1) as f64;
    let sy = target_height as f64 / source_height.max(1) as f64;
    let crop = active.crop.map(|(x, y, width, height)| {
        let scaled_width = ((width as f64 * sx).round() as u32)
            .max(1)
            .min(target_width);
        let scaled_height = ((height as f64 * sy).round() as u32)
            .max(1)
            .min(target_height);
        let scaled_x = ((x as f64 * sx).round() as u32).min(target_width - scaled_width);
        let scaled_y = ((y as f64 * sy).round() as u32).min(target_height - scaled_height);
        (scaled_x, scaled_y, scaled_width, scaled_height)
    });
    let resize = active.resize.map(|(width, height)| {
        let scaled_width = (((width as f64 * sx).round() as u32) & !1).max(2);
        let scaled_height = (((height as f64 * sy).round() as u32) & !1).max(2);
        (scaled_width, scaled_height)
    });
    ActiveEdits {
        cut: active.cut,
        crop,
        resize,
        speed: active.speed,
        volume_db: active.volume_db,
    }
}

fn source_proxy_cache_path(
    video: &Video,
    cache_dir: &Path,
    max_height: u32,
) -> anyhow::Result<PathBuf> {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

    fn mix(mut hash: u64, bytes: &[u8]) -> u64 {
        for byte in bytes {
            hash ^= *byte as u64;
            hash = hash.wrapping_mul(FNV_PRIME);
        }
        hash
    }

    let metadata = fs::metadata(&video.path)
        .with_context(|| format!("failed to stat {}", video.path.display()))?;
    let modified_nanos = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let canonical = fs::canonicalize(&video.path).unwrap_or_else(|_| video.path.clone());
    let mut hash = FNV_OFFSET;
    hash = mix(hash, b"source-proxy-v2");
    hash = mix(hash, canonical.to_string_lossy().as_bytes());
    hash = mix(hash, &metadata.len().to_le_bytes());
    hash = mix(hash, &modified_nanos.to_le_bytes());
    hash = mix(hash, &(max_height as u64).to_le_bytes());

    let file_name = format!(
        "{}_srcproxy_{}_{hash:016x}.mp4",
        source_stem(video),
        max_height
    );
    Ok(cache_dir.join(file_name))
}

fn source_fps(video: &Video) -> Option<f64> {
    video.streams.iter().find_map(|stream| match stream {
        Stream::Video { fps, .. } => *fps,
        _ => None,
    })
}

fn secs(duration: Duration) -> String {
    format!("{:.6}", duration.as_secs_f64())
}

fn atempo_chain(factor: f64) -> Vec<f64> {
    let mut remaining = factor;
    let mut parts = Vec::new();
    while remaining > 2.0 {
        parts.push(2.0);
        remaining /= 2.0;
    }
    while remaining < 0.5 {
        parts.push(0.5);
        remaining /= 0.5;
    }
    parts.push(remaining);
    parts
}

fn source_has_audio(video: &Video) -> bool {
    video
        .streams
        .iter()
        .any(|stream| matches!(stream, Stream::Audio { .. }))
}

fn source_stem(video: &Video) -> String {
    video
        .path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output".to_string())
}

fn append_encode_args(cmd: &mut Command, opts: &RenderOptions, has_audio: bool) {
    cmd.arg("-c:v")
        .arg("libx264")
        .arg("-crf")
        .arg(opts.video_crf.to_string())
        .arg("-preset")
        .arg(&opts.preset)
        .arg("-pix_fmt")
        .arg("yuv420p");
    if has_audio {
        cmd.arg("-c:a").arg("aac");
        if let Some(kbps) = opts.audio_bitrate_kbps {
            cmd.arg("-b:a").arg(format!("{kbps}k"));
        }
    }
}

fn run_ffmpeg(mut cmd: Command, what: &str) -> anyhow::Result<()> {
    let output = cmd
        .output()
        .with_context(|| format!("failed to run ffmpeg for {what}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "ffmpeg {what} failed ({}):\n{}",
            output.status,
            stderr.trim()
        );
    }
    Ok(())
}

fn source_dimensions(video: &Video) -> Option<(u32, u32)> {
    video.streams.iter().find_map(|stream| match stream {
        Stream::Video { width, height, .. } => Some((*width, *height)),
        _ => None,
    })
}
