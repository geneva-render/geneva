//! `subtitles --embed`: subtitle files added to a video as tracks, with
//! its streams copied and nothing decoded.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use anyhow::Result;
use geneva_media::embed::{
    DefaultTrack, EmbedContainer, EmbedError, EmbedJob, EmbedReport, EmbedTrack, FileText,
    LanguageTag, embed, read_file,
};
use geneva_timeline::Diagnostic;

use crate::{EXIT_INVALID, EXIT_RENDER, Format, media, report, verbs};

/// What happens to the subtitle tracks the source already has.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum SourceSubtitles {
    /// They stay, ahead of the new ones.
    Keep,
    /// They are left out.
    Drop,
}

/// The options of `subtitles --embed`.
pub struct Options<'a> {
    pub input: &'a Path,
    pub output: &'a Path,
    /// Each `--embed` as it was written.
    pub files: &'a [String],
    pub default: Option<&'a str>,
    pub source_subtitles: SourceSubtitles,
    pub allow_empty: bool,
    pub burn: bool,
    pub encode: &'a verbs::EncodeArgs,
}

/// One `--embed`, taken apart: `[LANG=]FILE[:name=NAME][:sdh][:forced]`.
#[derive(Debug, Default, PartialEq, Eq)]
struct Spec {
    language: Option<String>,
    file: String,
    name: Option<String>,
    hearing_impaired: bool,
    forced: bool,
}

impl Spec {
    fn parse(text: &str) -> Self {
        let mut spec = Self::default();
        let mut rest = text;
        // A language has none of the characters a path would, so
        // "./a=b.srt" is a file.
        if let Some((language, file)) = text.split_once('=') {
            if !language.contains(['.', '/', '\\', ':']) {
                spec.language = Some(language.to_owned());
                rest = file;
            }
        }
        rest = spec.take_marks(rest);
        if let Some((file, name)) = rest.split_once(":name=") {
            // Quotes are the shell's, unless the whole value was quoted.
            let name = name
                .strip_prefix('"')
                .and_then(|n| n.strip_suffix('"'))
                .unwrap_or(name);
            spec.name = Some(name.to_owned()).filter(|n| !n.is_empty());
            rest = spec.take_marks(file);
        }
        rest.clone_into(&mut spec.file);
        spec
    }

    /// Takes the marks off the end of `text`.
    fn take_marks<'t>(&mut self, mut text: &'t str) -> &'t str {
        loop {
            if let Some(rest) = text.strip_suffix(":sdh") {
                self.hearing_impaired = true;
                text = rest;
            } else if let Some(rest) = text.strip_suffix(":forced") {
                self.forced = true;
                text = rest;
            } else {
                return text;
            }
        }
    }
}

/// The encode options that were given, by their flags.
fn encode_flags(e: &verbs::EncodeArgs) -> Vec<&'static str> {
    [
        ("--crf", e.crf.is_some()),
        ("--preset", e.preset.is_some()),
        ("--codec", e.codec.is_some()),
        ("--profile", e.profile.is_some()),
        ("--tune", e.tune.is_some()),
        ("--keyframe-interval", e.keyframe_interval.is_some()),
        ("--max-bitrate", e.max_bitrate.is_some()),
        ("--audio-codec", e.audio_codec.is_some()),
        ("--audio-bitrate", e.audio_bitrate.is_some()),
        ("--sample-rate", e.sample_rate.is_some()),
        ("--channels", e.channels.is_some()),
        ("--keep-hdr", e.keep_hdr),
        ("--chunks", e.chunks.is_some()),
        ("--no-audio", e.no_audio),
        ("--renderer", e.renderer != media::RendererChoice::Auto),
        ("--exact", e.exact),
        ("--for", e.for_.is_some()),
        ("--fill", e.fill.is_some()),
    ]
    .into_iter()
    .filter_map(|(flag, given)| given.then_some(flag))
    .collect()
}

/// A subtitle file read, with what `--embed` said about it.
struct Input {
    path: String,
    track: EmbedTrack,
    found: FileText,
    /// This file's own warnings, which the report also lists under it.
    warnings: Vec<Diagnostic>,
}

/// Where a diagnostic about the `i`th `--embed` points.
fn embed_path(i: usize) -> String {
    format!("/embed/{i}")
}

/// Runs the command.
pub fn run(options: &Options, format: Format) -> Result<ExitCode> {
    let mut diagnostics = Vec::new();
    let mut job = None;
    let mut inputs = Vec::new();
    match prepare(options, &mut diagnostics) {
        Some((j, i)) => {
            job = Some(j);
            inputs = i;
        }
        None => debug_assert!(diagnostics.iter().any(Diagnostic::is_error)),
    }
    let Some(job) = job else {
        report(&diagnostics, format, None)?;
        return Ok(ExitCode::from(EXIT_INVALID));
    };
    if options.encode.show_timeline {
        println!(
            "{}",
            serde_json::to_string_pretty(&job_document(&job, &inputs))?
        );
        return Ok(ExitCode::SUCCESS);
    }

    let started = Instant::now();
    let progress = media::Progress::new(format.progress());
    let written = embed(&job, &|done, total| progress.bytes(done, total));
    let done = match written {
        Ok(done) => done,
        Err(error) => {
            diagnostics.extend(inputs.iter().flat_map(|i| i.warnings.clone()));
            let (diagnostic, exit) = explain(&error);
            diagnostics.push(diagnostic);
            report(
                &diagnostics,
                format,
                Some(serde_json::json!({ "ok": false })),
            )?;
            return Ok(ExitCode::from(exit));
        }
    };
    progress.finish_bytes(done.bytes, done.bytes);
    for (i, (input, track)) in inputs.iter_mut().zip(&done.tracks).enumerate() {
        let path = embed_path(i);
        if track.overlapping > 0 {
            input.warnings.insert(
                0,
                Diagnostic::warning(
                    "W460",
                    path.clone(),
                    format!(
                        "{} cues of {} overlap; a track shows one text at a time, so they share samples, one under the other",
                        track.overlapping, input.path
                    ),
                ),
            );
        }
        input
            .warnings
            .extend(skipped(&input.found, track.after_end, &input.path, path));
    }
    diagnostics.extend(inputs.iter().flat_map(|i| i.warnings.clone()));
    for item in &done.dropped {
        diagnostics.push(Diagnostic::warning(
            "W463",
            "/input",
            format!("not carried into the output: {item}"),
        ));
    }
    let seconds = started.elapsed().as_secs_f64();
    if format == Format::Human {
        report(&diagnostics, format, None)?;
        println!(
            "wrote {} ({} streams copied, {} subtitle track{} added, {:.1}s elapsed)",
            options.output.display(),
            done.streams.len(),
            done.tracks.len(),
            if done.tracks.len() == 1 { "" } else { "s" },
            seconds
        );
    } else {
        let result = result_document(options.output, &inputs, &done, seconds)?;
        report(&diagnostics, format, Some(result))?;
    }
    Ok(ExitCode::SUCCESS)
}

/// Checks the options and reads the subtitle files. `None` when
/// something is wrong, which `diagnostics` then says.
fn prepare(options: &Options, diagnostics: &mut Vec<Diagnostic>) -> Option<(EmbedJob, Vec<Input>)> {
    let mut refuse = |d: Diagnostic| diagnostics.push(d);
    if options.burn {
        refuse(
            Diagnostic::error("E462", "", "--burn and --embed cannot be given together")
                .with_help("burn one language first, then embed the others into that file"),
        );
    }
    let flags = encode_flags(options.encode);
    if !flags.is_empty() {
        refuse(
            Diagnostic::error(
                "E462",
                "",
                format!(
                    "{} cannot be given with --embed, which copies the streams and encodes nothing",
                    flags.join(", ")
                ),
            )
            .with_help("encode first with `geneva convert`, then embed into that file"),
        );
    }
    let container = EmbedContainer::from_path(options.output);
    if container.is_none() {
        refuse(
            Diagnostic::error("E464", "/output", "--embed writes .mp4, .m4v, .mov or .mkv")
                .with_value(options.output.display().to_string()),
        );
    }
    let default = match options.default {
        None => DefaultTrack::None,
        Some(d) if d.eq_ignore_ascii_case("none") => DefaultTrack::None,
        Some(d) => match LanguageTag::parse(d) {
            Ok(tag) => DefaultTrack::Language(tag),
            Err(reason) => {
                refuse(bad_language("/default", d, &reason));
                DefaultTrack::None
            }
        },
    };
    let mut inputs = Vec::new();
    for (i, text) in options.files.iter().enumerate() {
        let spec = Spec::parse(text);
        let path = embed_path(i);
        let language = match spec.language.as_deref().map(LanguageTag::parse) {
            None => Some(LanguageTag::undetermined()),
            Some(Ok(tag)) => Some(tag),
            Some(Err(reason)) => {
                let given = spec.language.as_deref().unwrap_or_default();
                refuse(bad_language(&path, given, &reason));
                None
            }
        };
        let found = match read(&spec.file) {
            Ok(found) => found,
            Err(reason) => {
                refuse(
                    Diagnostic::error("E461", path, format!("{}: {reason}", spec.file))
                        .with_help("--embed reads SubRip (.srt) and WebVTT (.vtt) files in UTF-8"),
                );
                continue;
            }
        };
        if found.cues.is_empty() && !options.allow_empty {
            refuse(
                Diagnostic::error(
                    "E465",
                    path,
                    format!("{} has no cues with text to show", spec.file),
                )
                .with_help("--allow-empty writes the track with no text in it"),
            );
            continue;
        }
        let Some(language) = language else { continue };
        let mut warnings = Vec::new();
        if found.markup_dropped > 0 {
            warnings.push(Diagnostic::warning(
                "W461",
                path,
                format!(
                    "{} cue{} of {} had a position, colour, font or voice, which the track does not carry",
                    found.markup_dropped,
                    if found.markup_dropped == 1 { "" } else { "s" },
                    spec.file
                ),
            ));
        }
        inputs.push(Input {
            path: spec.file,
            track: EmbedTrack {
                language,
                name: spec.name,
                hearing_impaired: spec.hearing_impaired,
                forced: spec.forced,
                cues: found.cues.clone(),
            },
            found,
            warnings,
        });
    }
    if diagnostics.iter().any(Diagnostic::is_error) {
        return None;
    }
    let job = EmbedJob {
        input: options.input.to_path_buf(),
        output: options.output.to_path_buf(),
        container: container?,
        tracks: inputs.iter().map(|i| i.track.clone()).collect(),
        default,
        drop_source_subtitles: options.source_subtitles == SourceSubtitles::Drop,
        memory_budget: geneva_render::limits::memory_budget(),
    };
    Some((job, inputs))
}

fn read(file: &str) -> Result<FileText, String> {
    let known = PathBuf::from(file)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("srt") || e.eq_ignore_ascii_case("vtt"));
    if !known {
        return Err("not a .srt or .vtt file".to_owned());
    }
    let bytes = std::fs::read(file).map_err(|e| e.to_string())?;
    read_file(&bytes)
}

fn bad_language(path: &str, given: &str, reason: &str) -> Diagnostic {
    Diagnostic::error("E463", path, format!("not a BCP 47 language tag: {reason}"))
        .with_value(given)
        .with_help(
            "write it as en, pt-BR or zh-Hant; a file whose name has a '=' in it as ./a=b.srt",
        )
}

/// The warning for cues that were left out, when any were.
fn skipped(found: &FileText, after_end: usize, file: &str, path: String) -> Option<Diagnostic> {
    let reasons: Vec<String> = [
        (found.empty, "with no text"),
        (found.no_duration, "that end where they start or before"),
        (after_end, "that start after the video ends"),
    ]
    .into_iter()
    .filter(|(n, _)| *n > 0)
    .map(|(n, why)| format!("{n} {why}"))
    .collect();
    (!reasons.is_empty()).then(|| {
        Diagnostic::warning(
            "W462",
            path,
            format!("cues of {file} left out: {}", reasons.join(", ")),
        )
    })
}

/// The diagnostic for a job that failed, and the exit status.
fn explain(error: &EmbedError) -> (Diagnostic, u8) {
    match error {
        EmbedError::NotCarried { message, suggest } => {
            let d = Diagnostic::error("E460", "/input", message);
            let d = match suggest {
                Some(ext) => d.with_help(format!(
                    "write {ext}, which carries every stream of this source; --embed never transcodes"
                )),
                None => d,
            };
            (d, EXIT_INVALID)
        }
        EmbedError::NoSuchDefault { available, .. } => (
            Diagnostic::error("E464", "/default", error.to_string())
                .with_help(format!("the tracks are in {}", available.join(", "))),
            EXIT_INVALID,
        ),
        EmbedError::Text(_) => (
            Diagnostic::error("E461", "/embed", error.to_string()),
            EXIT_INVALID,
        ),
        EmbedError::Source { .. } | EmbedError::Unavailable(_) => (
            Diagnostic::error("E501", "/input", error.to_string()),
            EXIT_RENDER,
        ),
        EmbedError::Write { .. } => (
            Diagnostic::error("E466", "/output", error.to_string()),
            EXIT_RENDER,
        ),
    }
}

/// The job as `--show-timeline` prints it.
fn job_document(job: &EmbedJob, inputs: &[Input]) -> serde_json::Value {
    let on = match &job.default {
        DefaultTrack::None => None,
        DefaultTrack::Language(tag) => job.tracks.iter().position(|t| t.language == *tag),
    };
    let tracks: Vec<_> = inputs
        .iter()
        .enumerate()
        .map(|(i, input)| {
            serde_json::json!({
                "language": input.track.language.as_str(),
                "file": input.path,
                "name": input.track.name,
                "default": on == Some(i),
                "sdh": input.track.hearing_impaired,
                "forced": input.track.forced,
            })
        })
        .collect();
    serde_json::json!({
        "input": job.input,
        "output": job.output,
        "source_subtitles": if job.drop_source_subtitles { "drop" } else { "keep" },
        "embed": tracks,
    })
}

fn result_document(
    output: &Path,
    inputs: &[Input],
    done: &EmbedReport,
    seconds: f64,
) -> Result<serde_json::Value> {
    let streams: Vec<_> = done
        .streams
        .iter()
        .map(|s| serde_json::json!({ "index": s.index, "kind": s.kind, "codec": s.codec }))
        .collect();
    let mut tracks = Vec::new();
    for (input, track) in inputs.iter().zip(&done.tracks) {
        tracks.push(serde_json::json!({
            "index": track.index,
            "file": input.path,
            "language": input.track.language.as_str(),
            "name": input.track.name,
            "default": track.default,
            "sdh": input.track.hearing_impaired,
            "forced": input.track.forced,
            "cues_read": input.found.read,
            "cues_written": track.cues,
            "samples": track.samples,
            "warnings": serde_json::to_value(&input.warnings)?,
        }));
    }
    Ok(serde_json::json!({
        "ok": true,
        "output": output,
        "content_type": media::content_type_for(output),
        "mode": "copy",
        "bytes": done.bytes,
        "duration": done.duration,
        "seconds": seconds,
        "peak_memory": geneva_render::limits::peak_memory(),
        "streams": streams,
        "subtitles": tracks,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_embed_is_taken_apart() {
        let spec = |t: &str| Spec::parse(t);
        assert_eq!(
            spec("it-IT=talk.it.srt:name=\"Italiano\""),
            Spec {
                language: Some("it-IT".to_owned()),
                file: "talk.it.srt".to_owned(),
                name: Some("Italiano".to_owned()),
                ..Spec::default()
            }
        );
        let s = spec("en=C:\\subs\\a.srt:sdh:name=English: full:forced");
        assert_eq!(s.file, "C:\\subs\\a.srt");
        assert_eq!(s.name.as_deref(), Some("English: full"));
        assert!(s.hearing_impaired && s.forced);
        let s = spec("talk.srt:name=a=b");
        assert_eq!((s.language, s.file.as_str()), (None, "talk.srt"));
        assert_eq!(s.name.as_deref(), Some("a=b"));
        assert_eq!(spec("./a=b.srt").file, "./a=b.srt");
        assert_eq!(spec("a=b.srt").language.as_deref(), Some("a"));
    }
}
