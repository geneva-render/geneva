//! The `geneva` command-line tool.

#![forbid(unsafe_code)]

mod embed;
mod farm;
mod guide;
mod media;
mod targets;
mod verbs;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand, ValueEnum};
use geneva_render::{RenderError, Renderer};
use geneva_timeline::{Composition, Diagnostic, Loaded, Ratio, Time, summarize};

/// Exit status when the timeline has validation errors.
const EXIT_INVALID: u8 = 1;
/// Exit status when rendering failed.
const EXIT_RENDER: u8 = 3;

#[derive(Parser)]
#[command(
    name = "geneva",
    version,
    about = "Composition and rendering engine for video",
    long_about = None,
    after_help = "Writing a timeline from a program or an agent: `geneva guide`.\n\
                  What a diagnostic means: `geneva explain E302`."
)]
struct Cli {
    /// Output format for diagnostics and results.
    #[arg(long, global = true, value_enum, default_value_t = Format::Human)]
    format: Format,
    /// Threads every pool may use: decoding, scaling, rendering, encoding.
    /// Default: the machine's, as the operating system allows this
    /// process (a cgroup quota on Linux); also `GENEVA_THREADS`.
    #[arg(long, global = true, value_name = "N")]
    threads: Option<usize>,
    /// What geneva's caches and frame queues may hold, such as `3G`;
    /// also `GENEVA_MEMORY_BUDGET`. A target, not a hard limit.
    #[arg(long, global = true, value_name = "SIZE")]
    memory_budget: Option<String>,
    /// Draw text only in the fonts the document ships (font assets,
    /// `@font-face`) and the built-in Liberation Sans, so the picture is
    /// the same on every machine; also `GENEVA_NO_SYSTEM_FONTS=1`.
    #[arg(long, global = true)]
    no_system_fonts: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Format {
    /// Readable text.
    Human,
    /// One JSON document, for tools and agents.
    Json,
}

impl Format {
    /// How a long run reports its progress in this format.
    fn progress(self) -> media::ProgressFormat {
        match self {
            Self::Human => media::ProgressFormat::Human,
            Self::Json => media::ProgressFormat::Json,
        }
    }
}

#[derive(Subcommand)]
enum Command {
    /// Check a timeline and report every problem with its location and a fix.
    Validate(ValidateArgs),
    /// Write one frame of a timeline, or one still of a video file, as a
    /// picture.
    Frame(FrameArgs),
    /// Render a whole timeline to a video file.
    Render(RenderArgs),
    /// Split a render into parts that separate processes or machines can
    /// render at the same time, and print the commands for each.
    Plan(PlanArgs),
    /// Put parts written by `render --frames` and `render --audio-only`
    /// together into the output, without re-encoding.
    Join(JoinArgs),
    /// Render a timeline on several machines: hand its parts out to
    /// `geneva worker` processes, here and elsewhere, and join them.
    Farm(FarmArgs),
    /// Render parts for a `geneva farm` until it has none left.
    Worker(WorkerArgs),
    /// Show what a media file contains.
    Probe(ProbeArgs),
    /// Print the JSON Schema of the timeline format.
    Schema,
    /// Re-encode a video, optionally changing its codec, size or frame rate.
    Convert(ConvertArgs),
    /// Change a video's size.
    Resize(ResizeArgs),
    /// Cut a range out of a video.
    Trim(TrimArgs),
    /// Join videos back to back.
    Concat(ConcatArgs),
    /// Place an image or video over a video.
    Overlay(OverlayArgs),
    /// Extract, remove, replace or mix a video's audio.
    Audio(AudioArgs),
    /// Add subtitle files as tracks, draw one into the picture, or extract
    /// a subtitle stream.
    Subtitles(SubtitlesArgs),
    /// List the destinations `--for` knows and what each one implies.
    Targets,
    /// Print the manual: how to drive geneva from a program, or one of
    /// the other pages.
    Guide(GuideArgs),
    /// Say what a diagnostic code means, such as E302.
    Explain(ExplainArgs),
}

#[derive(Args)]
struct GuideArgs {
    /// Which page to print. Defaults to the guide for programs and
    /// agents; `--list` names the rest.
    #[arg(value_name = "TOPIC")]
    topic: Option<String>,
    /// Name the pages instead of printing one.
    #[arg(long)]
    list: bool,
}

#[derive(Args)]
struct ExplainArgs {
    /// The code, such as E302. Case does not matter.
    #[arg(value_name = "CODE", required_unless_present = "list")]
    code: Option<String>,
    /// Print every documented code instead of one.
    #[arg(long)]
    list: bool,
}

#[derive(Args)]
struct TimelineArgs {
    /// Path to the timeline JSON file.
    timeline: PathBuf,
    /// Directory that asset paths are relative to. Defaults to the
    /// timeline's directory.
    #[arg(long, value_name = "DIR")]
    assets: Option<PathBuf>,
}

impl TimelineArgs {
    fn root(&self) -> PathBuf {
        self.assets
            .clone()
            .unwrap_or_else(|| timeline_dir(&self.timeline))
    }
}

#[derive(Args)]
struct ValidateArgs {
    #[command(flatten)]
    timeline: TimelineArgs,
    /// Also open the media assets to check that they exist and to learn
    /// their lengths.
    #[arg(long)]
    probe: bool,
}

#[derive(Args)]
struct FrameArgs {
    /// A timeline JSON file, or a video file.
    input: PathBuf,
    /// Directory that a timeline's asset paths are relative to. Defaults
    /// to the timeline's directory.
    #[arg(long, value_name = "DIR")]
    assets: Option<PathBuf>,
    /// Time of the frame, for example 1.5, "1.5s", "45f" or "00:00:01.5".
    /// A timeline defaults to 0. A video file defaults to a chosen frame:
    /// the first clear one after the opening, not dark, past the first
    /// motion, so a black leader or a phone clip's opening blur is
    /// skipped.
    #[arg(long, value_name = "TIME", conflicts_with = "frame")]
    at: Option<String>,
    /// Frame number instead of a time, starting at 0.
    #[arg(long, value_name = "N")]
    frame: Option<u64>,
    /// Where to write the picture: .png, or .jpg for JPEG.
    #[arg(short, long, value_name = "FILE", default_value = "frame.png")]
    output: PathBuf,
    /// Picture width in pixels; the frame's by default. The height
    /// follows when not given.
    #[arg(long)]
    width: Option<u32>,
    /// Picture height in pixels. The width follows when not given.
    #[arg(long)]
    height: Option<u32>,
    /// With a video file: print the compiled timeline instead of
    /// rendering.
    #[arg(long)]
    show_timeline: bool,
}

#[derive(Args)]
struct RenderArgs {
    #[command(flatten)]
    timeline: TimelineArgs,
    /// Output file; the extension selects the container unless the
    /// timeline sets one. When the timeline has `outputs`, a directory
    /// that every entry is written into.
    #[arg(short, long, value_name = "FILE|DIR")]
    output: PathBuf,
    /// Constant-quality level, overriding the timeline.
    #[arg(long)]
    crf: Option<u8>,
    /// Encoder preset, overriding the timeline.
    #[arg(long)]
    preset: Option<String>,
    /// Where the file is going (see `geneva targets`); sets the encode
    /// block for it without changing the timeline's size.
    #[arg(long = "for", value_name = "TARGET")]
    for_: Option<String>,
    /// Quality tier for --for: best, good (default) or eco.
    #[arg(long, value_enum, requires = "for_")]
    quality: Option<targets::Quality>,
    /// Size budget for --for, such as 25MB.
    #[arg(long, value_name = "SIZE", requires = "for_")]
    budget: Option<String>,
    /// Write no audio track.
    #[arg(long)]
    no_audio: bool,
    /// Which renderer composites the frames: auto (the GPU where one
    /// can be used, otherwise the CPU), cpu, or gpu (the CPU when no
    /// device opens, with a note).
    #[arg(long, value_enum, default_value = "auto")]
    renderer: media::RendererChoice,
    /// Cut on the exact frame instead of moving cuts to keyframes. With an
    /// H.264 source and the system's x264, only the frames from a cut to
    /// the next keyframe are re-encoded and the rest is copied (smart
    /// cut); otherwise everything is re-encoded.
    #[arg(long)]
    exact: bool,
    /// Render only output frames START..END (END not included), picture
    /// only, as one part for `geneva join`. `geneva plan` says which
    /// ranges to use.
    #[arg(long, value_name = "START..END", conflicts_with_all = ["audio_only", "for_"])]
    frames: Option<FrameRange>,
    /// Render only the sound, as the sound part for `geneva join`.
    #[arg(long, conflicts_with_all = ["no_audio", "for_"])]
    audio_only: bool,
    /// With --frames or --audio-only, a part of this `video` entry of
    /// the document's `outputs`: its size and encode settings.
    #[arg(long, value_name = "NAME")]
    rendition: Option<String>,
}

/// A range of output frames, written START..END.
#[derive(Clone)]
struct FrameRange(std::ops::Range<u64>);

impl std::str::FromStr for FrameRange {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (a, b) = s
            .split_once("..")
            .ok_or_else(|| format!("{s:?} is not START..END, such as 0..240"))?;
        let parse = |t: &str| {
            t.trim()
                .parse::<u64>()
                .map_err(|_| format!("{t:?} is not a frame number"))
        };
        let (start, end) = (parse(a)?, parse(b)?);
        if start >= end {
            return Err(format!("{s:?} is empty: the end must be past the start"));
        }
        Ok(Self(start..end))
    }
}

#[derive(Args)]
struct PlanArgs {
    #[command(flatten)]
    timeline: TimelineArgs,
    /// The final output file. The parts take its container and are named
    /// after it.
    #[arg(short, long, value_name = "FILE")]
    output: PathBuf,
    /// How many picture parts to cut the output into. Each part is at
    /// least 2 seconds, so a short output gets fewer.
    #[arg(long, value_name = "N")]
    parts: u32,
    /// Plan this `video` entry of the document's `outputs`, which a
    /// document with `outputs` needs.
    #[arg(long, value_name = "NAME")]
    rendition: Option<String>,
}

#[derive(Args)]
struct FarmArgs {
    #[command(flatten)]
    timeline: TimelineArgs,
    /// Output file, or the directory a document with `outputs` writes
    /// into.
    #[arg(short, long, value_name = "FILE|DIR")]
    output: PathBuf,
    /// How many picture parts; one per 10 seconds of output by default.
    /// Each is at least 2 seconds.
    #[arg(long, value_name = "N")]
    parts: Option<u32>,
    /// Address to listen on for workers. A random free port on every
    /// interface by default; the command for starting a worker is
    /// printed with the address to use.
    #[arg(long, value_name = "HOST:PORT", default_value = "0.0.0.0:0")]
    listen: String,
    /// The address workers are given, when they reach this machine some
    /// other way than at the listening address: through a forwarded
    /// port, a tunnel or a load balancer.
    #[arg(long, value_name = "URL")]
    url: Option<String>,
    /// The secret workers must present. Random by default, and printed.
    #[arg(long, value_name = "TOKEN", env = "GENEVA_FARM_TOKEN")]
    token: Option<String>,
    /// Workers to start on this machine. Each renders one part at a time
    /// on all the cores, so more than one here rarely helps. 0 renders
    /// only on workers that connect.
    #[arg(long, value_name = "N", default_value_t = 1)]
    local: u32,
    /// A shell command that starts one worker somewhere, run
    /// --launch-count times with GENEVA_FARM_URL, GENEVA_FARM_TOKEN and
    /// GENEVA_FARM_WORKER (0, 1, ...) in its environment, for example
    /// "ssh box2 geneva worker" or "docker run ... geneva worker".
    #[arg(long, value_name = "COMMAND")]
    launch: Option<String>,
    /// How many times to run --launch; once per part by default.
    #[arg(long, value_name = "N", requires = "launch")]
    launch_count: Option<u32>,
    /// Seconds a part may take before it is given to another worker as
    /// well, in case its worker has gone.
    #[arg(long, value_name = "SECONDS", default_value_t = 600)]
    part_timeout: u64,
    /// Constant-quality level, overriding the timeline.
    #[arg(long)]
    crf: Option<u8>,
    /// Encoder preset, overriding the timeline.
    #[arg(long)]
    preset: Option<String>,
    /// Write no audio track.
    #[arg(long)]
    no_audio: bool,
}

#[derive(Args)]
struct WorkerArgs {
    /// The farm's address, http://host:port, as `geneva farm` prints it.
    #[arg(long, value_name = "URL", env = "GENEVA_FARM_URL")]
    connect: String,
    /// The farm's token.
    #[arg(long, value_name = "TOKEN", env = "GENEVA_FARM_TOKEN")]
    token: String,
    /// A name for this worker in the farm's report; the host name by
    /// default.
    #[arg(long)]
    name: Option<String>,
    /// Where to keep the timeline's files and the parts while working. A
    /// new directory under the system's temporary one by default,
    /// removed at the end; a directory given here is kept, so a second
    /// job with the same files does not fetch them again.
    #[arg(long, value_name = "DIR")]
    dir: Option<PathBuf>,
    /// Take no new part once this many seconds have passed, for a worker
    /// that will be stopped at a known time, such as a serverless
    /// function with a time limit. A part already taken is finished.
    #[arg(long, value_name = "SECONDS", env = "GENEVA_WORKER_STOP_AFTER")]
    stop_after: Option<u64>,
}

#[derive(Args)]
struct JoinArgs {
    #[command(flatten)]
    timeline: TimelineArgs,
    /// The picture parts, in order.
    #[arg(required = true, value_name = "PART")]
    parts: Vec<PathBuf>,
    /// The sound part, from `render --audio-only`.
    #[arg(long, value_name = "FILE")]
    audio: Option<PathBuf>,
    /// Output file.
    #[arg(short, long, value_name = "FILE")]
    output: PathBuf,
    /// Join parts of this `video` entry of the document's `outputs`.
    #[arg(long, value_name = "NAME")]
    rendition: Option<String>,
}

#[derive(Args)]
struct ProbeArgs {
    /// Media file to inspect.
    file: PathBuf,
}

#[derive(Args)]
struct ConvertArgs {
    /// Input video.
    input: PathBuf,
    /// Output file. The extension selects the container.
    #[arg(short, long, value_name = "FILE")]
    output: PathBuf,
    /// Keep one rectangle of the picture: X,Y,WxH, or WxH for the middle
    /// (pixels or percentages, for example 240,0,1440x1080 or 56%x100%).
    /// The output takes its size unless --width or --height is given.
    #[arg(long, value_name = "RECT")]
    crop: Option<verbs::CropArg>,
    /// Play the source this many times faster (2) or slower (0.5); the
    /// pitch follows.
    #[arg(long, value_name = "FACTOR")]
    speed: Option<f64>,
    /// Output width in pixels. The height follows when not given.
    #[arg(long)]
    width: Option<u32>,
    /// Output height in pixels. The width follows when not given.
    #[arg(long)]
    height: Option<u32>,
    /// How to fit the picture when the shape changes (also the canvas
    /// --for builds): contain by default.
    #[arg(long, value_enum)]
    fit: Option<verbs::FitArg>,
    /// Output frame rate, for example 30 or 30000/1001.
    #[arg(long, value_name = "FPS")]
    fps: Option<String>,
    #[command(flatten)]
    encode: verbs::EncodeArgs,
}

#[derive(Args)]
struct ResizeArgs {
    /// Input video.
    input: PathBuf,
    /// Output file. The extension selects the container.
    #[arg(short, long, value_name = "FILE")]
    output: PathBuf,
    /// Keep one rectangle of the picture first: X,Y,WxH, or WxH for the
    /// middle (pixels or percentages).
    #[arg(long, value_name = "RECT")]
    crop: Option<verbs::CropArg>,
    /// Output width in pixels. The height follows when not given.
    #[arg(long, required_unless_present_any = ["height", "crop"])]
    width: Option<u32>,
    /// Output height in pixels. The width follows when not given.
    #[arg(long, required_unless_present_any = ["width", "crop"])]
    height: Option<u32>,
    /// How to fit the picture when the shape changes (also the canvas
    /// --for builds): contain by default.
    #[arg(long, value_enum)]
    fit: Option<verbs::FitArg>,
    #[command(flatten)]
    encode: verbs::EncodeArgs,
}

#[derive(Args)]
struct TrimArgs {
    /// Input video.
    input: PathBuf,
    /// Output file. The extension selects the container.
    #[arg(short, long, value_name = "FILE")]
    output: PathBuf,
    /// Where the kept range starts, for example 1.5, "1.5s", "45f" or
    /// "00:00:01.5". Defaults to the beginning.
    #[arg(long, value_name = "TIME")]
    from: Option<String>,
    /// Where the kept range ends. Defaults to the end.
    #[arg(long, value_name = "TIME", conflicts_with = "duration")]
    to: Option<String>,
    /// Length of the kept range, instead of an end time.
    #[arg(long, value_name = "TIME")]
    duration: Option<String>,
    /// Keep one rectangle of the picture: X,Y,WxH, or WxH for the middle
    /// (pixels or percentages). The output takes its size.
    #[arg(long, value_name = "RECT")]
    crop: Option<verbs::CropArg>,
    /// Play the kept range this many times faster (2) or slower (0.5);
    /// the pitch follows.
    #[arg(long, value_name = "FACTOR")]
    speed: Option<f64>,
    #[command(flatten)]
    encode: verbs::EncodeArgs,
}

#[derive(Args)]
struct ConcatArgs {
    /// Input videos, in order.
    #[arg(required = true, num_args = 2..)]
    inputs: Vec<PathBuf>,
    /// Output file. The extension selects the container.
    #[arg(short, long, value_name = "FILE")]
    output: PathBuf,
    /// Cross-fade between inputs over this long instead of cutting. Both
    /// clips are visible at once and the sound crosses at constant power.
    #[arg(long, value_name = "TIME", conflicts_with = "fade")]
    crossfade: Option<String>,
    /// Dip through a color between inputs over this long instead of
    /// cutting. Only one clip is visible at a time and the sound goes to
    /// silence and back.
    #[arg(long, value_name = "TIME")]
    fade: Option<String>,
    /// The color --fade dips through. Black by default.
    #[arg(long, value_name = "COLOR", requires = "fade")]
    fade_color: Option<String>,
    #[command(flatten)]
    encode: verbs::EncodeArgs,
}

#[derive(Args)]
struct OverlayArgs {
    /// Input video.
    input: PathBuf,
    /// Image or video to place on top.
    overlay: PathBuf,
    /// Output file. The extension selects the container.
    #[arg(short, long, value_name = "FILE")]
    output: PathBuf,
    /// Where to put the overlay.
    #[arg(long, value_enum, default_value_t = verbs::Corner::TopRight)]
    at: verbs::Corner,
    /// Distance from the edges in pixels.
    #[arg(long, default_value_t = 24.0)]
    margin: f64,
    /// Scale factor applied to the overlay.
    #[arg(long, default_value_t = 1.0)]
    scale: f64,
    /// Opacity from 0 to 1.
    #[arg(long, default_value_t = 1.0)]
    opacity: f64,
    /// When the overlay appears. Defaults to the beginning.
    #[arg(long, value_name = "TIME")]
    start: Option<String>,
    /// How long the overlay stays. Defaults to the end of the video.
    #[arg(long, value_name = "TIME")]
    duration: Option<String>,
    #[command(flatten)]
    encode: verbs::EncodeArgs,
}

#[derive(Args)]
#[command(group = clap::ArgGroup::new("operation")
    .required(true)
    .args(["extract", "mute", "replace", "mix"]))]
struct AudioArgs {
    /// Input file.
    input: PathBuf,
    /// Output file. For --extract, an audio extension such as .m4a, .ogg,
    /// .flac or .wav.
    #[arg(short, long, value_name = "FILE")]
    output: PathBuf,
    /// Write only the audio, to an audio file.
    #[arg(long)]
    extract: bool,
    /// Drop the audio track.
    #[arg(long)]
    mute: bool,
    /// Replace the audio with this file's.
    #[arg(long, value_name = "FILE")]
    replace: Option<PathBuf>,
    /// Mix this file's audio in with the original.
    #[arg(long, value_name = "FILE")]
    mix: Option<PathBuf>,
    /// With --extract: write 16 kHz mono, what speech recognizers want.
    #[arg(long, requires = "extract")]
    speech: bool,
    /// Gain in decibels applied to the mixed-in audio.
    #[arg(
        long,
        default_value_t = 0.0,
        requires = "mix",
        allow_negative_numbers = true
    )]
    gain: f64,
    #[command(flatten)]
    encode: verbs::EncodeArgs,
}

#[derive(Args)]
#[command(group = clap::ArgGroup::new("operation")
    .required(true)
    .multiple(true)
    .args(["extract", "add", "burn", "embed"]))]
struct SubtitlesArgs {
    /// Input file.
    input: PathBuf,
    /// Output file: a video file for --embed, --add and --burn, or a .srt
    /// or .vtt file for --extract.
    #[arg(short, long, value_name = "FILE")]
    output: PathBuf,
    /// Write one subtitle stream of the input to a subtitle file.
    #[arg(long, conflicts_with_all = ["add", "embed"])]
    extract: bool,
    /// Which subtitle stream to extract, counting from 0.
    #[arg(long, default_value_t = 0, requires = "extract")]
    track: usize,
    /// Subtitle file (.srt or .vtt) to add as a track the viewer can
    /// switch on, with every stream of the input copied and none decoded;
    /// repeatable. LANG is a BCP 47 tag; after the file, :name=NAME names
    /// the track, :sdh marks it for the hard of hearing and :forced as
    /// always shown.
    #[arg(long, value_name = "[LANG=]FILE", conflicts_with = "add")]
    embed: Vec<String>,
    /// Which --embed or source subtitle track is on when the file opens:
    /// a language, or none (the default).
    #[arg(long, value_name = "LANG|none", requires = "embed")]
    default: Option<String>,
    /// What --embed does with subtitle tracks the input already has.
    #[arg(long, value_enum, default_value = "keep", requires = "embed")]
    source_subtitles: embed::SourceSubtitles,
    /// With --embed: write a track for a file with no cues instead of
    /// refusing it.
    #[arg(long, requires = "embed")]
    allow_empty: bool,
    /// Subtitle file (.srt or .vtt) to attach as a stream; repeatable.
    #[arg(long, value_name = "FILE")]
    add: Vec<PathBuf>,
    /// Language code for each --add, in the same order; repeatable.
    #[arg(long, value_name = "CODE", requires = "add")]
    language: Vec<String>,
    /// Caption file to draw into the picture: .srt, .vtt, or the .json a
    /// speech recogniser writes, whose word times allow --highlight.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["add", "extract"])]
    burn: Option<PathBuf>,
    /// Where burned-in subtitles sit.
    #[arg(long, default_value = "bottom", requires = "burn")]
    position: verbs::SubtitlePosition,
    /// Distance from the top or bottom edge in pixels; by default the
    /// title-safe inset (--safe), at least 5% of the height.
    #[arg(long, value_name = "PX", requires = "burn")]
    margin: Option<f64>,
    /// JSON object of text fields merged over the default look, for
    /// example '{"size": 36, "color": "#ffdd00", "background": "#00000080"}'.
    #[arg(long, value_name = "JSON", requires = "burn")]
    style: Option<String>,
    /// Title-safe inset as a percentage of each dimension; cues outside it
    /// get a note. 0 turns the note off.
    #[arg(long, default_value_t = 5.0, value_name = "PERCENT", requires = "burn")]
    safe: f64,
    /// Shrink cues that do not fit the title-safe area until they do,
    /// down to half their size; each one shrunk is reported.
    #[arg(long, requires = "burn")]
    fit: bool,
    /// Color for the word being said, which needs a --burn file with word
    /// times in it.
    #[arg(long, value_name = "COLOR", requires = "burn")]
    highlight: Option<String>,
    #[command(flatten)]
    encode: verbs::EncodeArgs,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Err(err) = apply_limits(&cli) {
        eprintln!("error: {err:#}");
        return ExitCode::from(2);
    }
    match run(cli) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::from(2)
        }
    }
}

/// Applies `--threads` and `--memory-budget`, or their environment
/// variables, before anything starts a pool.
fn apply_limits(cli: &Cli) -> Result<()> {
    let threads = match cli.threads {
        Some(n) => Some(n),
        None => match std::env::var("GENEVA_THREADS") {
            Ok(v) if !v.trim().is_empty() => Some(
                v.trim()
                    .parse()
                    .map_err(|_| anyhow::anyhow!("GENEVA_THREADS={v:?} is not a number"))?,
            ),
            _ => None,
        },
    };
    if let Some(n) = threads {
        if n == 0 {
            anyhow::bail!("--threads takes a count of one or more");
        }
        geneva_render::limits::set_threads(n);
        // The global pool every parallel loop runs on, at the count.
        rayon::ThreadPoolBuilder::new()
            .num_threads(n)
            .build_global()
            .map_err(|e| anyhow::anyhow!("could not start {n} threads: {e}"))?;
    }
    if cli.no_system_fonts
        || std::env::var("GENEVA_NO_SYSTEM_FONTS").is_ok_and(|v| !v.is_empty() && v != "0")
    {
        geneva_render::set_system_fonts(false);
    }
    let budget = match &cli.memory_budget {
        Some(s) => Some(s.clone()),
        None => std::env::var("GENEVA_MEMORY_BUDGET")
            .ok()
            .filter(|v| !v.trim().is_empty()),
    };
    if let Some(text) = budget {
        let bytes = geneva_render::limits::parse_size(&text).map_err(|e| anyhow::anyhow!(e))?;
        geneva_render::limits::set_memory_budget(bytes);
    }
    Ok(())
}

/// W407 for each clip that drew letters no font had, as boxes: the
/// letters, their code points and how many one frame drew.
fn missing_glyph_warnings(missing: &[(String, Vec<(char, usize)>)]) -> Vec<Diagnostic> {
    missing
        .iter()
        .map(|(clip, letters)| {
            let listed: Vec<String> = letters
                .iter()
                .map(|(ch, n)| format!("{ch} (U+{:04X}) x{n}", u32::from(*ch)))
                .collect();
            let fonts = if geneva_render::system_fonts() {
                "the document's fonts or the machine's"
            } else {
                "the document's fonts"
            };
            Diagnostic::warning(
                "W407",
                clip.clone(),
                format!(
                    "no font among {fonts} has these letters, so they are drawn as boxes: {}",
                    listed.join(", ")
                ),
            )
            .with_help("add a font asset that covers them, and name it in the font list")
        })
        .collect()
}

fn run(cli: Cli) -> Result<ExitCode> {
    match cli.command {
        Command::Schema => {
            println!(
                "{}",
                serde_json::to_string_pretty(&geneva_timeline::json_schema())?
            );
            Ok(ExitCode::SUCCESS)
        }
        Command::Validate(args) => {
            let loaded = load_timeline(&args.timeline, args.probe, args.probe)?;
            report(&loaded.diagnostics, cli.format, None)?;
            Ok(if loaded.is_ok() {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(EXIT_INVALID)
            })
        }
        Command::Probe(args) => {
            let info = media::probe(&args.file)?;
            match cli.format {
                Format::Json => println!("{}", serde_json::to_string_pretty(&info)?),
                Format::Human => print!("{}", media::describe(&args.file, &info)),
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Frame(args) => {
            let is_timeline = args
                .input
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("json"));
            if !is_timeline {
                // A video file: the frame is an entry of a one-clip
                // document, chosen when no time is given.
                let at = match (&args.at, args.frame) {
                    (Some(text), _) => parse_time("--at", Some(text))?,
                    (None, Some(n)) => parse_time("--frame", Some(&format!("{n}f")))?,
                    (None, None) => None,
                };
                let compiled = verbs::still(&args.input, at, args.width, args.height)?;
                let encode = verbs::EncodeArgs {
                    show_timeline: args.show_timeline,
                    ..Default::default()
                };
                return run_verb(&compiled, &args.output, &encode, cli.format);
            }
            let timeline = TimelineArgs {
                timeline: args.input.clone(),
                assets: args.assets.clone(),
            };
            let loaded = load_timeline(&timeline, true, false)?;
            let Some(comp) = &loaded.composition else {
                report(&loaded.diagnostics, cli.format, None)?;
                return Ok(ExitCode::from(EXIT_INVALID));
            };
            // The frame a render shows at that time, drawn at the time it
            // starts, so what is checked here is what the video holds.
            let time = match (&args.at, args.frame) {
                (Some(text), _) => {
                    let t = Time::parse(text)
                        .map_err(|e| anyhow::anyhow!("--at: {e}"))?
                        .resolve(comp.fps);
                    comp.frame_time((t * comp.fps).floor().max(0) as u64)
                }
                (None, Some(n)) => comp.frame_time(n),
                (None, None) => Ratio::ZERO,
            };
            let mut renderer = media::renderer(timeline.root());
            let mut diagnostics = loaded.diagnostics.clone();
            match renderer.render_frame(comp, time) {
                Ok(frame) => {
                    diagnostics.extend(missing_glyph_warnings(&renderer.take_missing_glyphs()));
                    let (width, height) =
                        picture_size(comp.width, comp.height, args.width, args.height);
                    let rgba = media::scale_picture(
                        &frame.to_rgba8(),
                        comp.width,
                        comp.height,
                        (width, height),
                    );
                    media::write_picture(&rgba, width, height, &args.output)
                        .with_context(|| format!("writing {}", args.output.display()))?;
                    let frame_index = (time * comp.fps).floor();
                    let result = serde_json::json!({
                        "ok": true,
                        "output": args.output,
                        "content_type": media::content_type_for(&args.output),
                        "time": time.to_string(),
                        "frame": frame_index,
                        "width": width,
                        "height": height,
                    });
                    if cli.format == Format::Human {
                        report(&diagnostics, cli.format, None)?;
                        println!(
                            "wrote {} ({}×{}, frame {} at {}s)",
                            args.output.display(),
                            width,
                            height,
                            frame_index,
                            time
                        );
                    } else {
                        report(&diagnostics, cli.format, Some(result))?;
                    }
                    Ok(ExitCode::SUCCESS)
                }
                Err(err) => {
                    diagnostics.push(render_diagnostic(&err));
                    report(
                        &diagnostics,
                        cli.format,
                        Some(serde_json::json!({ "ok": false })),
                    )?;
                    Ok(ExitCode::from(EXIT_RENDER))
                }
            }
        }
        Command::Render(args) => {
            let mut loaded = load_timeline(&args.timeline, true, false)?;
            let mut size_limit = None;
            if let Some(name) = &args.for_ {
                let text = std::fs::read_to_string(&args.timeline.timeline)?;
                if let Ok(mut tl) = serde_json::from_str::<geneva_timeline::Timeline>(&text) {
                    let (extra, limit) = apply_target(
                        &mut tl,
                        &loaded,
                        name,
                        args.quality,
                        args.budget.as_deref(),
                        args.crf,
                        None,
                        false,
                        &args.output,
                        !args.no_audio,
                        false,
                        false,
                    )?;
                    size_limit = limit;
                    let text = serde_json::to_string_pretty(&tl)?;
                    loaded = load_text(&text, &args.timeline.root(), true, false);
                    loaded.diagnostics.extend(extra);
                }
            }
            if args.rendition.is_some() && args.frames.is_none() && !args.audio_only {
                anyhow::bail!("--rendition goes with --frames or --audio-only");
            }
            let size = narrow_to_rendition(&mut loaded, args.rendition.as_deref())?;
            let overrides = media::RenderOverrides {
                renderer: args.renderer,
                crf: args.crf,
                preset: args.preset.clone(),
                no_audio: args.no_audio,
                exact: args.exact,
                picture_as_is: false,
                size,
            };
            let part = match (&args.frames, args.audio_only) {
                (Some(range), _) => Some(media::Part::Frames(range.0.clone())),
                (None, true) => Some(media::Part::Audio),
                (None, false) => None,
            };
            let job = part.as_ref().map_or(RenderJob::Whole, RenderJob::Part);
            render_to(
                &loaded,
                &args.timeline.root(),
                &args.output,
                &overrides,
                cli.format,
                size_limit.as_ref(),
                &job,
            )
        }
        Command::Plan(args) => plan_parts(&args, cli.format),
        Command::Farm(args) => {
            let text = std::fs::read_to_string(&args.timeline.timeline)
                .with_context(|| format!("reading {}", args.timeline.timeline.display()))?;
            let root = args.timeline.root();
            let (loaded, files) = load_text_listing_files(&text, &root);
            let parts = args.parts.unwrap_or_else(|| {
                loaded
                    .composition
                    .as_ref()
                    .map_or(1, |c| (c.duration.to_f64() / 10.0).ceil().max(1.0) as u32)
            });
            let options = farm::FarmOptions {
                parts,
                listen: args.listen.clone(),
                url: args.url.clone(),
                token: args.token.clone(),
                local: args.local,
                launch: args.launch.clone(),
                launch_count: args.launch_count,
                part_timeout: std::time::Duration::from_secs(args.part_timeout),
                files,
                timeline: text,
                diagnostics: farm::diagnostic_keys(&loaded.diagnostics),
            };
            let overrides = media::RenderOverrides {
                renderer: media::RendererChoice::Cpu,
                crf: args.crf,
                preset: args.preset.clone(),
                no_audio: args.no_audio,
                exact: false,
                picture_as_is: false,
                size: None,
            };
            render_to(
                &loaded,
                &root,
                &args.output,
                &overrides,
                cli.format,
                None,
                &RenderJob::Farm(&options),
            )
        }
        Command::Worker(args) => run_worker(&args, cli.format),
        Command::Join(args) => {
            let mut loaded = load_timeline(&args.timeline, true, false)?;
            let size = narrow_to_rendition(&mut loaded, args.rendition.as_deref())?;
            let overrides = media::RenderOverrides {
                renderer: media::RendererChoice::Cpu,
                crf: None,
                preset: None,
                no_audio: false,
                exact: false,
                picture_as_is: false,
                size,
            };
            render_to(
                &loaded,
                &args.timeline.root(),
                &args.output,
                &overrides,
                cli.format,
                None,
                &RenderJob::Join {
                    parts: &args.parts,
                    audio: args.audio.as_deref(),
                },
            )
        }
        Command::Convert(args) => {
            let fps = args
                .fps
                .as_deref()
                .map(|f| geneva_timeline::Fps::parse(f).map_err(|e| anyhow::anyhow!("--fps: {e}")))
                .transpose()?;
            let compiled = verbs::convert(
                &args.input,
                args.crop.as_ref(),
                args.speed,
                args.width,
                args.height,
                args.fit,
                fps,
                &args.encode,
            )?;
            run_verb(&compiled, &args.output, &args.encode, cli.format)
        }
        Command::Resize(args) => {
            let compiled = verbs::convert(
                &args.input,
                args.crop.as_ref(),
                None,
                args.width,
                args.height,
                args.fit,
                None,
                &args.encode,
            )?;
            run_verb(&compiled, &args.output, &args.encode, cli.format)
        }
        Command::Trim(args) => {
            let compiled = verbs::trim(
                &args.input,
                parse_time("--from", args.from.as_deref())?,
                parse_time("--to", args.to.as_deref())?,
                parse_time("--duration", args.duration.as_deref())?,
                args.crop.as_ref(),
                args.speed,
                &args.encode,
            )?;
            run_verb(&compiled, &args.output, &args.encode, cli.format)
        }
        Command::Concat(args) => {
            let transition = match (&args.crossfade, &args.fade) {
                (Some(_), _) => parse_time("--crossfade", args.crossfade.as_deref())?
                    .map(|d| (verbs::TransitionKind::Crossfade, d)),
                (_, Some(_)) => parse_time("--fade", args.fade.as_deref())?
                    .map(|d| (verbs::TransitionKind::Fade, d)),
                _ => None,
            };
            let join = verbs::Join {
                transition,
                color: args.fade_color.clone(),
            };
            let compiled = verbs::concat(&args.inputs, &join, &args.encode)?;
            run_verb(&compiled, &args.output, &args.encode, cli.format)
        }
        Command::Overlay(args) => {
            let placement = verbs::Placement {
                corner: args.at,
                margin: args.margin,
                scale: args.scale,
                opacity: args.opacity,
                start: parse_time("--start", args.start.as_deref())?,
                duration: parse_time("--duration", args.duration.as_deref())?,
            };
            let compiled = verbs::overlay(&args.input, &args.overlay, &placement, &args.encode)?;
            run_verb(&compiled, &args.output, &args.encode, cli.format)
        }
        Command::Audio(args) => {
            let op = if args.extract {
                verbs::AudioOp::Extract
            } else if args.mute {
                verbs::AudioOp::Mute
            } else if let Some(p) = &args.replace {
                verbs::AudioOp::Replace(p.clone())
            } else if let Some(p) = &args.mix {
                verbs::AudioOp::Mix(p.clone(), args.gain)
            } else {
                anyhow::bail!("choose one of --extract, --mute, --replace or --mix");
            };
            let compiled = verbs::audio(&args.input, &op, args.speech, &args.encode)?;
            run_verb(&compiled, &args.output, &args.encode, cli.format)
        }
        Command::Targets => {
            if cli.format == Format::Json {
                println!("{}", serde_json::to_string_pretty(&targets::table())?);
            } else {
                targets::print_table();
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Guide(args) => {
            print_guide(&args, cli.format)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Explain(args) => {
            print_explanation(&args, cli.format)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Subtitles(args) => {
            if !args.embed.is_empty() {
                let options = embed::Options {
                    input: &args.input,
                    output: &args.output,
                    files: &args.embed,
                    default: args.default.as_deref(),
                    source_subtitles: args.source_subtitles,
                    allow_empty: args.allow_empty,
                    burn: args.burn.is_some(),
                    encode: &args.encode,
                };
                return embed::run(&options, cli.format);
            }
            if args.extract {
                let cues = media::read_subtitles(&args.input, args.track)?;
                let ext = args
                    .output
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("");
                let text = match geneva_media::subtitles::SubtitleFormat::from_extension(ext) {
                    Some(geneva_media::subtitles::SubtitleFormat::Srt) => {
                        geneva_media::subtitles::write_srt(&cues)
                    }
                    Some(geneva_media::subtitles::SubtitleFormat::WebVtt) => {
                        geneva_media::subtitles::write_webvtt(&cues)
                    }
                    None => anyhow::bail!("the output must end in .srt or .vtt"),
                };
                std::fs::write(&args.output, text)
                    .with_context(|| format!("writing {}", args.output.display()))?;
                if cli.format == Format::Json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "ok": true,
                            "output": args.output,
                            "content_type": media::content_type_for(&args.output),
                            "cues": cues.len(),
                        }))?
                    );
                } else {
                    println!("wrote {} ({} cues)", args.output.display(), cues.len());
                }
                return Ok(ExitCode::SUCCESS);
            }
            if let Some(file) = &args.burn {
                let opts = verbs::BurnOptions {
                    file: file.clone(),
                    position: args.position,
                    margin: args.margin,
                    style: args.style.clone(),
                    safe: args.safe,
                    fit: args.fit,
                    highlight: args.highlight.clone(),
                };
                let compiled = verbs::burn_subtitles(&args.input, &opts, &args.encode)?;
                return run_verb(&compiled, &args.output, &args.encode, cli.format);
            }
            if args.add.is_empty() {
                anyhow::bail!("give --embed FILE, --add FILE, --burn FILE or --extract");
            }
            if args.language.len() > args.add.len() {
                anyhow::bail!("more --language values than --add files");
            }
            let files: Vec<verbs::SubtitleFile> = args
                .add
                .iter()
                .enumerate()
                .map(|(i, p)| verbs::SubtitleFile {
                    path: p.clone(),
                    language: args.language.get(i).cloned(),
                })
                .collect();
            let compiled = verbs::add_subtitles(&args.input, &files, &args.encode)?;
            run_verb(&compiled, &args.output, &args.encode, cli.format)
        }
    }
}

fn parse_time(flag: &str, text: Option<&str>) -> Result<Option<Time>> {
    text.map(|t| Time::parse(t).map_err(|e| anyhow::anyhow!("{flag}: {e}")))
        .transpose()
}

/// Renders a compiled verb, or prints its timeline when asked to.
fn run_verb(
    compiled: &verbs::Compiled,
    output: &Path,
    encode: &verbs::EncodeArgs,
    format: Format,
) -> Result<ExitCode> {
    let mut timeline = compiled.timeline.clone();
    let mut extra = compiled.diagnostics.clone();
    let mut size_limit = None;
    // A verb that writes one file of a multi-output document names the
    // file; the document's directory is the file's, and the entry takes
    // its name.
    let mut output = output.to_path_buf();
    if timeline.outputs.len() == 1 && output.extension().is_some() {
        let file = output
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        for spec in timeline.outputs.values_mut() {
            spec.path = Some(file.clone());
        }
        output = timeline_dir(&output);
    }
    let output = output.as_path();
    let mut picture_as_is = false;
    if let Some(name) = &encode.for_ {
        // A first resolution gives the facts the target needs (the size
        // and length the verb arrived at); the target then rewrites the
        // output block and the timeline is resolved again. A source that
        // already fits the target, used as it is, is copied instead: the
        // target would only force a re-encode to the same thing.
        let text = serde_json::to_string_pretty(&timeline)?;
        let first = load_compiled(&text, &compiled.root);
        let verdict = fits_target_as_is(&first, &compiled.root, name, encode, output)?;
        if let Some(note) = verdict.as_is {
            extra.push(Diagnostic::note("N600", "", note));
        } else {
            // A target that only wants the sound changed leaves the
            // picture alone: the quality it writes is what to encode
            // with, not a reason to encode.
            picture_as_is = verdict.picture_as_is;
            let (notes, limit) = apply_target(
                &mut timeline,
                &first,
                name,
                encode.quality,
                encode.budget.as_deref(),
                encode.crf,
                encode.codec.map(Into::into),
                true,
                output,
                !encode.no_audio,
                // The blurred copy is what a reframe wants, so it is
                // what a portrait target does unless bars are asked for.
                encode.fill != Some(verbs::FillArg::Bars),
                picture_as_is,
            )?;
            extra.extend(notes);
            size_limit = limit;
        }
    }
    verbs::apply_rate_flags(&mut timeline, encode);
    let text = serde_json::to_string_pretty(&timeline)?;
    if encode.show_timeline {
        println!("{text}");
        if format == Format::Human {
            for d in &extra {
                eprint!("{d}");
            }
            if compiled.root.as_os_str().is_empty() {
                eprintln!(
                    "asset paths are absolute: the inputs share no folder, being on different drives"
                );
            } else {
                eprintln!("asset paths are relative to {}", compiled.root.display());
            }
        }
        return Ok(ExitCode::SUCCESS);
    }
    let mut loaded = load_compiled(&text, &compiled.root);
    loaded.diagnostics.extend(extra);
    let overrides = media::RenderOverrides {
        renderer: encode.renderer,
        crf: encode.crf,
        preset: encode.preset.clone(),
        no_audio: encode.no_audio,
        exact: encode.exact,
        picture_as_is,
        size: None,
    };
    render_to(
        &loaded,
        &compiled.root,
        output,
        &overrides,
        format,
        size_limit.as_ref(),
        &RenderJob::Whole,
    )
}

/// A target's size limit in bytes, with the target's name for the report.
type SizeLimit = Option<(String, u64)>;

/// Applies a `--for` target to a timeline: the facts come from `resolved`
/// (a first resolution of the same document). Returns the target's
/// diagnostics and the size limit to check the written file against.
#[allow(clippy::too_many_arguments)]
#[allow(
    clippy::fn_params_excessive_bools,
    reason = "each is a separate switch of the verb that asked for the target"
)]
fn apply_target(
    timeline: &mut geneva_timeline::Timeline,
    resolved: &Loaded,
    name: &str,
    quality: Option<targets::Quality>,
    budget: Option<&str>,
    crf: Option<u8>,
    codec: Option<geneva_timeline::schema::VideoCodec>,
    resize: bool,
    output: &Path,
    audio: bool,
    fill_blur: bool,
    picture_as_is: bool,
) -> Result<(Vec<Diagnostic>, SizeLimit)> {
    let target = targets::find(name).ok_or_else(|| {
        anyhow::anyhow!(
            "unknown target {name:?}; the targets are {} (see `geneva targets`)",
            targets::names()
        )
    })?;
    let budget = budget
        .map(targets::parse_budget)
        .transpose()
        .map_err(|e| anyhow::anyhow!("--budget: {e}"))?;
    let Some(comp) = &resolved.composition else {
        // The document does not resolve; its own errors are reported by
        // the caller, and the target has nothing to decide from.
        return Ok((Vec::new(), None));
    };
    let facts = targets::Facts {
        width: comp.width,
        height: comp.height,
        fps: comp.fps,
        duration: Some(comp.duration),
        audio,
    };
    let extension = output.extension().and_then(|e| e.to_str());
    let opts = targets::Options {
        target,
        quality,
        budget,
        crf,
        codec,
        resize,
        extension,
        fill_blur,
        picture_as_is,
    };
    let notes = targets::apply(timeline, &facts, &opts);
    let limit = match (budget, target.max_bytes) {
        (Some(b), Some(m)) => Some(b.min(m)),
        (b, m) => b.or(m),
    }
    .map(|bytes| (target.name.to_owned(), bytes));
    Ok((notes, limit))
}

/// Renders a loaded timeline to `output` and reports the outcome.
/// Plans a render in parts: the frame ranges, the file each part is
/// written to and the command that writes it, and the command that joins
/// them. The ranges come from the same planner as chunked encoding.
/// With `--rendition`, narrows `loaded` to that `video` entry of its
/// `outputs` (see [`media::Rendition`]) and returns the size its picture
/// is scaled to, when that is not the canvas.
fn narrow_to_rendition(loaded: &mut Loaded, name: Option<&str>) -> Result<Option<(u32, u32)>> {
    let (Some(name), Some(comp)) = (name, loaded.composition.as_mut()) else {
        return Ok(None);
    };
    let rendition =
        media::Rendition::named(comp, name).map_err(|e| anyhow::anyhow!("--rendition: {e}"))?;
    *comp = rendition.comp;
    Ok(rendition.size)
}

fn plan_parts(args: &PlanArgs, format: Format) -> Result<ExitCode> {
    let mut loaded = load_timeline(&args.timeline, true, false)?;
    narrow_to_rendition(&mut loaded, args.rendition.as_deref())?;
    let Some(comp) = &loaded.composition else {
        report(&loaded.diagnostics, format, None)?;
        return Ok(ExitCode::from(EXIT_INVALID));
    };
    let mut diagnostics = loaded.diagnostics.clone();
    let has_sound = match media::can_split(comp, &args.output) {
        Ok(sound) => sound,
        Err(reason) => {
            diagnostics.push(
                Diagnostic::error("E504", "", format!("cannot render in parts: {reason}"))
                    .with_help("render it in one run with `geneva render`"),
            );
            report(
                &diagnostics,
                format,
                Some(serde_json::json!({ "ok": false, "reason": reason })),
            )?;
            return Ok(ExitCode::from(EXIT_RENDER));
        }
    };
    let keyframe_interval = comp
        .encode
        .as_ref()
        .and_then(|e| e.video.as_ref())
        .and_then(|v| v.keyframe_interval);
    let ranges = geneva_media::chunks::split_frames(comp, keyframe_interval, args.parts.max(1));
    let dir = args
        .output
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let stem = args
        .output
        .file_stem()
        .map_or_else(|| "output".to_owned(), |s| s.to_string_lossy().into_owned());
    let ext = args
        .output
        .extension()
        .map_or_else(|| "mkv".to_owned(), |e| e.to_string_lossy().into_owned());
    let mut base = vec![
        "geneva".to_owned(),
        "render".to_owned(),
        args.timeline.timeline.display().to_string(),
    ];
    if let Some(assets) = &args.timeline.assets {
        base.extend(["--assets".to_owned(), assets.display().to_string()]);
    }
    if let Some(name) = &args.rendition {
        base.extend(["--rendition".to_owned(), name.clone()]);
    }
    let command = |extra: &[String]| {
        base.iter()
            .chain(extra)
            .map(|w| shell_word(w))
            .collect::<Vec<_>>()
            .join(" ")
    };
    let seconds = |f: u64| (Ratio::from_int(f as i64) / comp.fps).to_f64();
    let mut part_files = Vec::new();
    let parts: Vec<serde_json::Value> = ranges
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let file = dir.join(format!("{stem}.part-{i:03}.{ext}"));
            part_files.push(file.display().to_string());
            serde_json::json!({
                "frames": [r.start, r.end],
                "start": seconds(r.start),
                "end": seconds(r.end),
                "output": file,
                "command": command(&[
                    "--frames".to_owned(),
                    format!("{}..{}", r.start, r.end),
                    "-o".to_owned(),
                    file.display().to_string(),
                ]),
            })
        })
        .collect();
    let audio_file = has_sound.then(|| dir.join(format!("{stem}.audio.{ext}")));
    let audio = audio_file.as_ref().map(|file| {
        serde_json::json!({
            "output": file,
            "command": command(&[
                "--audio-only".to_owned(),
                "-o".to_owned(),
                file.display().to_string(),
            ]),
        })
    });
    let mut join = vec![
        "geneva".to_owned(),
        "join".to_owned(),
        args.timeline.timeline.display().to_string(),
    ];
    if let Some(assets) = &args.timeline.assets {
        join.extend(["--assets".to_owned(), assets.display().to_string()]);
    }
    if let Some(name) = &args.rendition {
        join.extend(["--rendition".to_owned(), name.clone()]);
    }
    join.extend(part_files);
    if let Some(file) = &audio_file {
        join.extend(["--audio".to_owned(), file.display().to_string()]);
    }
    join.extend(["-o".to_owned(), args.output.display().to_string()]);
    let join = join
        .iter()
        .map(|w| shell_word(w))
        .collect::<Vec<_>>()
        .join(" ");
    if ranges.len() < args.parts as usize {
        diagnostics.push(Diagnostic::note(
            "N600",
            "",
            format!(
                "{} parts rather than {}: each part is at least 2 seconds",
                ranges.len(),
                args.parts
            ),
        ));
    }
    let result = serde_json::json!({
        "ok": true,
        "output": args.output,
        "frames": comp.frame_count(),
        "duration": comp.duration,
        "parts": parts,
        "audio": audio,
        "join": join,
    });
    if format == Format::Human {
        report(&diagnostics, format, None)?;
        println!(
            "{} parts of {} frames in all; run each of these, on any machine with the same geneva and the assets:",
            ranges.len(),
            comp.frame_count()
        );
        for p in &parts {
            println!("  {}", p["command"].as_str().unwrap_or_default());
        }
        if let Some(a) = &audio {
            println!("  {}", a["command"].as_str().unwrap_or_default());
        }
        println!("then put them together:\n  {join}");
    } else {
        report(&diagnostics, format, Some(result))?;
    }
    Ok(ExitCode::SUCCESS)
}

/// `word` as one word for a POSIX shell: as it is when it has nothing
/// the shell reads, otherwise in single quotes.
fn shell_word(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:,+@%".contains(c));
    if plain {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// Runs `geneva worker`: renders parts for a farm until it has none
/// left, and reports what it did.
fn run_worker(args: &WorkerArgs, format: Format) -> Result<ExitCode> {
    let name = args.name.clone().unwrap_or_else(|| {
        std::env::var("HOSTNAME")
            .or_else(|_| std::env::var("COMPUTERNAME"))
            .unwrap_or_else(|_| "worker".to_owned())
    });
    let load = |text: &str, root: &Path| load_text(text, root, true, false);
    let result = farm::work(
        &args.connect,
        &args.token,
        &name,
        args.dir.as_deref(),
        args.stop_after.map(std::time::Duration::from_secs),
        &load,
        format.progress(),
        format == Format::Human,
    );
    match result {
        Ok(report) => {
            let parts: Vec<serde_json::Value> = report
                .parts
                .iter()
                .map(|(i, what, secs)| serde_json::json!({ "part": i, "what": what, "seconds": secs }))
                .collect();
            if let Some(reason) = &report.refused {
                let diagnostics = vec![Diagnostic::error("E505", "", reason.clone())];
                report_diagnostics_or_json(
                    &diagnostics,
                    format,
                    serde_json::json!({ "ok": false, "parts": parts }),
                )?;
                return Ok(ExitCode::from(EXIT_RENDER));
            }
            if format == Format::Human {
                let why = if report.stopped {
                    "the --stop-after time has passed"
                } else {
                    "the farm has no more"
                };
                println!("rendered {} parts; {why}", parts.len());
            } else {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "ok": true,
                        "parts": parts,
                        "stopped": report.stopped,
                    }))?
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Err(reason) => {
            let diagnostics = vec![Diagnostic::error("E505", "", reason)];
            report_diagnostics_or_json(&diagnostics, format, serde_json::json!({ "ok": false }))?;
            Ok(ExitCode::from(EXIT_RENDER))
        }
    }
}

fn report_diagnostics_or_json(
    diagnostics: &[Diagnostic],
    format: Format,
    result: serde_json::Value,
) -> Result<()> {
    report(diagnostics, format, Some(result))
}

/// What `render_to` writes: the whole output, one part of it for a
/// render split across machines, or the parts put together.
enum RenderJob<'a> {
    Whole,
    Part(&'a media::Part),
    Join {
        parts: &'a [PathBuf],
        audio: Option<&'a Path>,
    },
    Farm(&'a farm::FarmOptions),
}

fn render_to(
    loaded: &Loaded,
    root: &Path,
    output: &Path,
    overrides: &media::RenderOverrides,
    format: Format,
    size_limit: Option<&(String, u64)>,
    job: &RenderJob<'_>,
) -> Result<ExitCode> {
    let Some(comp) = &loaded.composition else {
        report(&loaded.diagnostics, format, None)?;
        return Ok(ExitCode::from(EXIT_INVALID));
    };
    if !comp.outputs.is_empty() && matches!(job, RenderJob::Whole | RenderJob::Farm(_)) {
        let farm = match job {
            RenderJob::Farm(options) => Some(*options),
            _ => None,
        };
        return render_outputs_to(loaded, root, output, overrides, format, size_limit, farm);
    }
    let mut diagnostics = loaded.diagnostics.clone();
    let progress = media::Progress::new(format.progress());
    let rendered = match job {
        RenderJob::Whole => media::render(comp, root, output, overrides, &progress),
        RenderJob::Part(part) => media::render_part(comp, root, output, overrides, part, &progress),
        RenderJob::Join { parts, audio } => {
            media::join_parts(comp, root, output, overrides, parts, *audio)
        }
        RenderJob::Farm(options) => farm::run(
            comp,
            root,
            output,
            overrides,
            options,
            format == Format::Human,
        ),
    };
    match rendered {
        Ok(stats) => {
            for note in &stats.notes {
                diagnostics.push(Diagnostic::note("N600", "", note.clone()));
            }
            for warning in &stats.warnings {
                diagnostics.push(Diagnostic::warning("W455", "", warning.clone()));
            }
            diagnostics.extend(missing_glyph_warnings(&stats.missing_glyphs));
            if let Some((target, max)) = size_limit {
                let written = std::fs::metadata(output).map_or(0, |m| m.len());
                if written > *max {
                    diagnostics.push(
                        Diagnostic::warning(
                            "W412",
                            "",
                            format!(
                                "the output is {}; {target} allows {}",
                                targets::human_size(written),
                                targets::human_size(*max)
                            ),
                        )
                        .with_help("a lower --quality, a smaller --budget or a shorter video brings it down"),
                    );
                }
            }
            let result = serde_json::json!({
                "ok": true,
                "output": output,
                "content_type": media::content_type_for(output),
                "mode": stats.mode.as_str(),
                "frames": stats.frames,
                "duration": stats.duration,
                "seconds": stats.seconds,
                "threads": geneva_render::limits::threads(),
                "peak_memory": geneva_render::limits::peak_memory(),
            });
            if format == Format::Human {
                report(&diagnostics, format, None)?;
                if stats.mode == media::RenderMode::CopyPicture {
                    println!(
                        "wrote {} ({}s, picture copied without re-encoding, sound encoded, {:.1}s elapsed)",
                        output.display(),
                        stats.duration,
                        stats.seconds
                    );
                } else if stats.mode == media::RenderMode::Copy {
                    println!(
                        "wrote {} ({}s, streams copied without re-encoding, {:.1}s elapsed)",
                        output.display(),
                        stats.duration,
                        stats.seconds
                    );
                } else if stats.frames == 0 {
                    println!(
                        "wrote {} ({}s of audio, {:.1}s elapsed)",
                        output.display(),
                        stats.duration,
                        stats.seconds
                    );
                } else {
                    println!(
                        "wrote {} ({} frames, {}s of video, {:.1}s elapsed)",
                        output.display(),
                        stats.frames,
                        stats.duration,
                        stats.seconds
                    );
                }
            } else {
                report(&diagnostics, format, Some(result))?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Err(err) => {
            diagnostics.push(render_diagnostic(&err));
            report(
                &diagnostics,
                format,
                Some(serde_json::json!({ "ok": false })),
            )?;
            Ok(ExitCode::from(EXIT_RENDER))
        }
    }
}

/// Renders every entry of a timeline's `outputs` into the directory `dir`
/// in one pass and reports each file written.
fn render_outputs_to(
    loaded: &Loaded,
    root: &Path,
    dir: &Path,
    overrides: &media::RenderOverrides,
    format: Format,
    size_limit: Option<&(String, u64)>,
    farm: Option<&farm::FarmOptions>,
) -> Result<ExitCode> {
    let comp = loaded.composition.as_ref().expect("checked by the caller");
    let mut diagnostics = loaded.diagnostics.clone();
    let progress = media::Progress::new(format.progress());
    let made = match farm {
        Some(options) => {
            farm::run_outputs(comp, root, dir, overrides, options, format == Format::Human)
        }
        None => media::render_outputs(comp, root, dir, overrides, &progress),
    };
    match made {
        Ok((outputs, stats)) => {
            for note in &stats.notes {
                diagnostics.push(Diagnostic::note("N600", "", note.clone()));
            }
            for warning in &stats.warnings {
                diagnostics.push(Diagnostic::warning("W455", "", warning.clone()));
            }
            diagnostics.extend(missing_glyph_warnings(&stats.missing_glyphs));
            if let Some((target, max)) = size_limit {
                for o in outputs
                    .iter()
                    .filter(|o| o.kind == "video" && o.bytes > *max)
                {
                    diagnostics.push(
                        Diagnostic::warning(
                            "W412",
                            "",
                            format!(
                                "{} is {}; {target} allows {}",
                                o.path.display(),
                                targets::human_size(o.bytes),
                                targets::human_size(*max)
                            ),
                        )
                        .with_help("a lower --quality, a smaller --budget or a shorter video brings it down"),
                    );
                }
            }
            let result = serde_json::json!({
                "ok": true,
                "directory": dir,
                "outputs": outputs,
                "frames": stats.frames,
                "duration": stats.duration,
                "seconds": stats.seconds,
                "threads": geneva_render::limits::threads(),
                "peak_memory": geneva_render::limits::peak_memory(),
            });
            if format == Format::Human {
                report(&diagnostics, format, None)?;
                for o in &outputs {
                    let how = match o.mode {
                        "copy" => ", streams copied without re-encoding".to_owned(),
                        "copy-picture" => {
                            ", picture copied without re-encoding, sound encoded".to_owned()
                        }
                        "render" => String::new(),
                        other => format!(", {other}"),
                    };
                    println!(
                        "wrote {} ({}, {}{how})",
                        o.path.display(),
                        o.kind.replace('-', " "),
                        targets::human_size(o.bytes)
                    );
                }
                println!(
                    "{} output{} from {} frame{}, {}s of video, {:.1}s elapsed",
                    outputs.len(),
                    if outputs.len() == 1 { "" } else { "s" },
                    stats.frames,
                    if stats.frames == 1 { "" } else { "s" },
                    stats.duration,
                    stats.seconds
                );
            } else {
                report(&diagnostics, format, Some(result))?;
            }
            Ok(ExitCode::SUCCESS)
        }
        Err(err) => {
            diagnostics.push(render_diagnostic(&err));
            report(
                &diagnostics,
                format,
                Some(serde_json::json!({ "ok": false })),
            )?;
            Ok(ExitCode::from(EXIT_RENDER))
        }
    }
}

/// Whether a `--for` target is already met by the sources as the verb
/// uses them, so a stream copy gives what the target would encode. The
/// composition must be copyable (the planner's judgement) and every
/// source must fit the target's codec, size, rate and bitrate caps;
/// any quality ask on the command line re-encodes regardless. Returns
/// the note to report.
/// What a `--for` target has to do to the sources it was given.
#[derive(Default)]
struct TargetVerdict {
    /// Nothing: every source already fits, so the files are copied.
    /// Carries the note that says so.
    as_is: Option<String>,
    /// Nothing to the picture, which is copied while the sound is
    /// brought to the target's loudness or cleaned and encoded beside
    /// it. False when the picture has to be re-encoded anyway.
    picture_as_is: bool,
}

fn fits_target_as_is(
    first: &Loaded,
    root: &Path,
    target_name: &str,
    encode: &verbs::EncodeArgs,
    output: &Path,
) -> Result<TargetVerdict> {
    let asks_encode = encode.crf.is_some()
        || encode.preset.is_some()
        || encode.codec.is_some()
        || encode.profile.is_some()
        || encode.tune.is_some()
        || encode.keyframe_interval.is_some()
        || encode.max_bitrate.is_some()
        || encode.audio_codec.is_some()
        || encode.audio_bitrate.is_some()
        || encode.sample_rate.is_some()
        || encode.channels.is_some()
        || encode.quality.is_some()
        || encode.budget.is_some()
        || encode.exact
        || encode.keep_hdr
        || encode.fill.is_some();
    if asks_encode {
        return Ok(TargetVerdict::default());
    }
    let Some(target) = targets::find(target_name) else {
        return Ok(TargetVerdict::default());
    };
    let Some(comp) = &first.composition else {
        return Ok(TargetVerdict::default());
    };
    let Some(sources) = media::copy_sources(comp, root, output)? else {
        return Ok(TargetVerdict::default());
    };
    let mut facts = Vec::new();
    // The picture of every source has to need nothing, since one output
    // carries one picture.
    let mut picture_as_is = true;
    let mut whole = true;
    for path in &sources {
        let fit = verbs::fits_target(path, target)?;
        picture_as_is &= fit.picture;
        match fit.whole {
            Some(f) => facts.push(format!(
                "{} ({f})",
                path.file_name().map_or_else(
                    || path.display().to_string(),
                    |n| n.to_string_lossy().into_owned()
                )
            )),
            None => whole = false,
        }
    }
    if !whole {
        return Ok(TargetVerdict {
            as_is: None,
            picture_as_is,
        });
    }
    Ok(TargetVerdict {
        as_is: Some(format!(
            "{} already fits {target_name}: copied, not re-encoded",
            facts.join(", ")
        )),
        picture_as_is,
    })
}

/// A picture size from a frame size and an optional width or height,
/// keeping the aspect when one is missing.
fn picture_size(width: u32, height: u32, want_w: Option<u32>, want_h: Option<u32>) -> (u32, u32) {
    match (want_w, want_h) {
        (None, None) => (width, height),
        (Some(w), Some(h)) => (w.max(1), h.max(1)),
        (Some(w), None) => (
            w.max(1),
            ((f64::from(w) * f64::from(height) / f64::from(width.max(1))).round() as u32).max(1),
        ),
        (None, Some(h)) => (
            ((f64::from(h) * f64::from(width) / f64::from(height.max(1))).round() as u32).max(1),
            h.max(1),
        ),
    }
}

fn render_diagnostic(err: &RenderError) -> Diagnostic {
    let path = match err {
        RenderError::Unsupported { path, .. } => path.clone(),
        _ => String::new(),
    };
    Diagnostic::error(err.code(), path, err.to_string())
}

/// Reads and resolves a timeline file, probing media assets for their
/// lengths when `probe` is set and media support is available.
fn load_timeline(args: &TimelineArgs, probe: bool, measure: bool) -> Result<Loaded> {
    let text = std::fs::read_to_string(&args.timeline)
        .with_context(|| format!("reading {}", args.timeline.display()))?;
    Ok(load_text(&text, &args.root(), probe, measure))
}

/// Resolves the timeline a verb compiled. An empty root means its inputs
/// share no folder (files on two Windows drives), and the paths in it are
/// the absolute ones given on the command line.
fn load_compiled(text: &str, root: &Path) -> Loaded {
    load_text_with(text, root, true, false, root.as_os_str().is_empty())
}

/// Resolves timeline text whose asset paths are relative to `root`.
/// `measure` also decodes the audio of every asset for its report.
fn load_text(text: &str, root: &Path, probe: bool, measure: bool) -> Loaded {
    load_text_with(text, root, probe, measure, false)
}

/// Loads a timeline as `render` does, and names every file under the
/// root the load read or looked for: the assets' `src` and the files
/// markup points at. These are what another machine needs to render it.
#[cfg_attr(not(feature = "media"), allow(dead_code))]
fn load_text_listing_files(text: &str, root: &Path) -> (Loaded, Vec<String>) {
    let info = media::probe_assets(text, root, false);
    let mut loaded = geneva_timeline::load_with(text, &info);
    loaded.diagnostics.extend(info.diagnostics());
    if loaded.diagnostics.iter().any(Diagnostic::is_error) {
        loaded.composition = None;
    }
    let mut files: std::collections::BTreeSet<String> = info.touched().into_iter().collect();
    if let Ok(timeline) = geneva_timeline::parse(text) {
        files.extend(timeline.assets.values().map(|a| a.src.clone()));
    }
    (loaded, files.into_iter().collect())
}

fn load_text_with(
    text: &str,
    root: &Path,
    probe: bool,
    measure: bool,
    absolute_paths: bool,
) -> Loaded {
    let mut loaded = if probe {
        let info = media::probe_assets(text, root, measure).with_absolute_paths(absolute_paths);
        let mut loaded = geneva_timeline::load_with(text, &info);
        loaded.diagnostics.extend(info.diagnostics());
        loaded
    } else {
        geneva_timeline::load_with(
            text,
            &media::ProbedAssets::fonts_only(text, root).with_absolute_paths(absolute_paths),
        )
    };
    loaded.diagnostics.sort_by(|a, b| {
        b.severity
            .cmp(&a.severity)
            .then_with(|| a.path.cmp(&b.path))
    });
    if loaded.diagnostics.iter().any(Diagnostic::is_error) {
        loaded.composition = None;
    }
    loaded
}

/// Prints a page of the manual, or names the pages.
///
/// Under `--format json` the page comes back as one document, as every
/// other command's result does, so a caller reading stdout as JSON is
/// not surprised by Markdown.
fn print_guide(args: &GuideArgs, format: Format) -> Result<()> {
    if args.list {
        let topics: Vec<serde_json::Value> = guide::TOPICS
            .iter()
            .map(|t| serde_json::json!({ "topic": t.name, "about": t.about }))
            .collect();
        match format {
            Format::Json => println!("{}", serde_json::to_string_pretty(&topics)?),
            Format::Human => {
                let width = guide::TOPICS
                    .iter()
                    .map(|t| t.name.len())
                    .max()
                    .unwrap_or(0);
                for t in guide::TOPICS {
                    println!("{:width$}  {}", t.name, t.about);
                }
                println!("\nPrint one with `geneva guide <topic>`.");
            }
        }
        return Ok(());
    }
    let name = args.topic.as_deref().unwrap_or(guide::TOPICS[0].name);
    let topic = guide::topic(name)?;
    match format {
        Format::Json => println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "topic": topic.name,
                "about": topic.about,
                "text": topic.text,
            }))?
        ),
        Format::Human => print!("{}", topic.text),
    }
    Ok(())
}

/// Says what one diagnostic code means, or lists them all.
fn print_explanation(args: &ExplainArgs, format: Format) -> Result<()> {
    let entries = match &args.code {
        Some(code) => {
            let found = guide::explain(code);
            if found.is_empty() {
                anyhow::bail!(
                    "no diagnostic {}; `geneva explain --list` names every code",
                    code.trim().to_ascii_uppercase()
                );
            }
            found
        }
        None => guide::entries(),
    };
    match format {
        Format::Json => {
            let rows: Vec<serde_json::Value> = entries
                .iter()
                .map(|e| {
                    serde_json::json!({
                        "code": e.code,
                        "severity": e.severity,
                        "section": e.section,
                        "meaning": e.meaning,
                    })
                })
                .collect();
            println!("{}", serde_json::to_string_pretty(&rows)?);
        }
        Format::Human if args.list => {
            for e in &entries {
                println!("{}  {}", e.code, e.meaning);
            }
        }
        Format::Human => {
            for e in &entries {
                println!("{}[{}]: {}", e.severity, e.code, e.meaning);
                println!("  in {}", e.section);
            }
            println!("\nThe whole page: `geneva guide errors`.");
        }
    }
    Ok(())
}

fn timeline_dir(path: &Path) -> PathBuf {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
}

/// Prints diagnostics. In JSON mode the whole result is one document on
/// stdout; in human mode diagnostics go to stderr so stdout stays clean.
fn report(
    diagnostics: &[Diagnostic],
    format: Format,
    result: Option<serde_json::Value>,
) -> Result<()> {
    let summary = summarize(diagnostics);
    match format {
        Format::Json => {
            let mut doc = result.unwrap_or_else(|| serde_json::json!({ "ok": summary.is_ok() }));
            doc["diagnostics"] = serde_json::to_value(diagnostics)?;
            doc["summary"] = serde_json::to_value(summary)?;
            println!("{}", serde_json::to_string_pretty(&doc)?);
        }
        Format::Human => {
            for d in diagnostics {
                eprint!("{d}");
            }
            if diagnostics.is_empty() {
                eprintln!("ok: no problems found");
            } else {
                let mut parts = Vec::new();
                for (n, label) in [
                    (summary.errors, "error"),
                    (summary.warnings, "warning"),
                    (summary.notes, "note"),
                ] {
                    if n > 0 {
                        parts.push(format!("{n} {label}{}", if n == 1 { "" } else { "s" }));
                    }
                }
                eprintln!(
                    "{}: {}",
                    if summary.is_ok() { "ok" } else { "invalid" },
                    parts.join(", ")
                );
            }
        }
    }
    Ok(())
}

#[allow(dead_code)]
fn _assert_composition_is_used(_: &Composition) {}
