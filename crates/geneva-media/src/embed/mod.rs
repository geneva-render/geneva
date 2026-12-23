//! Subtitle tracks added to a file whose streams are only copied.
//!
//! An MP4 or QuickTime source going to either of those is not remuxed:
//! its index is read, the new tracks are added to it, and the media data
//! is copied as it lies ([`movie`]). Nothing about the streams has to be
//! understood, so nothing about them is lost. Every other pair of
//! containers (Matroska on either side, a fragmented source) goes packet
//! by packet through the media libraries, still without a decoder.

mod bmff;
mod language;
#[cfg(feature = "media")]
pub(crate) mod matroska;
pub(crate) mod movie;
#[cfg(test)]
mod tests;
pub(crate) mod text;

use std::path::{Path, PathBuf};

use thiserror::Error;

pub use language::LanguageTag;
pub use text::{FileText, TextCue, read_file};

/// A container this can write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbedContainer {
    /// `.mp4`.
    Mp4,
    /// `.m4v`: MP4 with the brand Apple players look for.
    M4v,
    /// `.mov`.
    Mov,
    /// `.mkv`.
    Mkv,
}

impl EmbedContainer {
    /// Picks the container from a file's extension.
    pub fn from_path(path: &Path) -> Option<Self> {
        match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "mp4" => Some(Self::Mp4),
            "m4v" => Some(Self::M4v),
            "mov" => Some(Self::Mov),
            "mkv" => Some(Self::Mkv),
            _ => None,
        }
    }

    /// The extension, with its dot.
    pub fn extension(self) -> &'static str {
        match self {
            Self::Mp4 => ".mp4",
            Self::M4v => ".m4v",
            Self::Mov => ".mov",
            Self::Mkv => ".mkv",
        }
    }
}

/// A track to add.
#[derive(Debug, Clone)]
pub struct EmbedTrack {
    /// The language.
    pub language: LanguageTag,
    /// The name players show in place of the language.
    pub name: Option<String>,
    /// For the deaf and hard of hearing.
    pub hearing_impaired: bool,
    /// Shown whatever the viewer chose.
    pub forced: bool,
    /// The cues, sorted by start time, 0 being the first frame shown.
    pub cues: Vec<TextCue>,
}

/// Which subtitle track is on when the file opens.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum DefaultTrack {
    /// None of them.
    #[default]
    None,
    /// The first track in this language, the added ones being looked at
    /// before the source's own.
    Language(LanguageTag),
}

/// What to make.
#[derive(Debug, Clone)]
pub struct EmbedJob {
    /// The source.
    pub input: PathBuf,
    /// The file to write.
    pub output: PathBuf,
    /// The container to write.
    pub container: EmbedContainer,
    /// The tracks to add, in order.
    pub tracks: Vec<EmbedTrack>,
    /// Which one is on.
    pub default: DefaultTrack,
    /// Whether the source's own subtitle tracks are left out.
    pub drop_source_subtitles: bool,
    /// The most memory to use, when there is a limit.
    pub memory_budget: Option<u64>,
}

/// A stream of the source that is in the output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopiedStream {
    /// Its place among the output's streams.
    pub index: usize,
    /// `video`, `audio`, `subtitle` or `data`.
    pub kind: &'static str,
    /// The codec's name, or its code in the source where it has no name
    /// here.
    pub codec: String,
}

/// What was written for one added track.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WrittenTrack {
    /// Its place among the output's streams.
    pub index: usize,
    /// Whether it is on when the file opens.
    pub default: bool,
    /// Cues in the output.
    pub cues: usize,
    /// Samples in the output, the empty ones between cues included.
    pub samples: usize,
    /// Cues that were laid into shared samples because they overlap.
    pub overlapping: usize,
    /// Cues left out because they start after the end.
    pub after_end: usize,
}

/// What was made.
#[derive(Debug, Clone, Default)]
pub struct EmbedReport {
    /// The streams copied from the source.
    pub streams: Vec<CopiedStream>,
    /// The tracks added, in the order given.
    pub tracks: Vec<WrittenTrack>,
    /// What the source had that the output does not, one sentence each.
    pub dropped: Vec<String>,
    /// The output's length in seconds.
    pub duration: f64,
    /// The output's size in bytes.
    pub bytes: u64,
}

/// Why the file could not be made.
#[derive(Debug, Error)]
pub enum EmbedError {
    /// The source cannot be read, or not as a container.
    #[error("{path}: {reason}")]
    Source {
        /// The source.
        path: PathBuf,
        /// What is wrong.
        reason: String,
    },
    /// The output container does not carry one of the source's streams.
    #[error("{message}")]
    NotCarried {
        /// Which stream, and which container.
        message: String,
        /// The extension of a container that would carry them all.
        suggest: Option<&'static str>,
    },
    /// No subtitle track is in the language asked for as the default.
    #[error("no subtitle track is in the language {language:?}")]
    NoSuchDefault {
        /// The language asked for.
        language: String,
        /// The languages there are.
        available: Vec<String>,
    },
    /// A track's text does not fit the format.
    #[error("{0}")]
    Text(String),
    /// The output could not be written.
    #[error("{path}: {reason}")]
    Write {
        /// The output.
        path: PathBuf,
        /// What is wrong.
        reason: String,
    },
    /// This build has no media support, which the pair of containers needs.
    #[error("{0} needs a build with the `media` feature")]
    Unavailable(String),
}

/// Reports bytes done and bytes in all while the file is copied.
pub type ByteProgress<'a> = &'a dyn Fn(u64, u64);

/// Makes the file. Everything that can be refused is refused before the
/// output is opened; a failure after that removes what was written.
pub fn embed(job: &EmbedJob, progress: ByteProgress) -> Result<EmbedReport, EmbedError> {
    let source_error = |e: &std::io::Error| EmbedError::Source {
        path: job.input.clone(),
        reason: e.to_string(),
    };
    let input = std::fs::File::open(&job.input).map_err(|e| source_error(&e))?;
    if same_file(&job.input, &job.output) {
        return Err(EmbedError::Write {
            path: job.output.clone(),
            reason: "the output is the source itself; write to another file".to_owned(),
        });
    }
    let layout = movie::Layout::read(&input).map_err(|e| source_error(&e))?;
    let result = match layout {
        movie::Layout::Movie(m) if job.container != EmbedContainer::Mkv => {
            movie::embed(&input, &m, job, progress)
        }
        _ => through_libraries(job, progress),
    };
    result.map(|mut report| {
        report.bytes = std::fs::metadata(&job.output).map_or(0, |m| m.len());
        report
    })
}

#[cfg(feature = "media")]
fn through_libraries(job: &EmbedJob, progress: ByteProgress) -> Result<EmbedReport, EmbedError> {
    crate::codecs::embed_by_packets(job, progress)
}

#[cfg(not(feature = "media"))]
fn through_libraries(job: &EmbedJob, _: ByteProgress) -> Result<EmbedReport, EmbedError> {
    Err(EmbedError::Unavailable(format!(
        "writing {} from this source",
        job.container.extension()
    )))
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Which subtitle track is on: `added` are the languages of the new ones,
/// `source` those of the ones already there. The index counts the source's
/// first, as the output does.
pub(crate) fn choose_default(
    wanted: &DefaultTrack,
    source: &[Option<String>],
    added: &[EmbedTrack],
) -> Result<Option<usize>, EmbedError> {
    let DefaultTrack::Language(tag) = wanted else {
        return Ok(None);
    };
    if let Some(i) = added.iter().position(|t| t.language == *tag) {
        return Ok(Some(source.len() + i));
    }
    let found = source.iter().position(|l| {
        l.as_deref()
            .and_then(|l| LanguageTag::parse(l).ok())
            .is_some_and(|l| l == *tag)
    });
    if found.is_some() {
        return Ok(found);
    }
    let mut available: Vec<String> = added
        .iter()
        .map(|t| t.language.as_str().to_owned())
        .collect();
    available.extend(source.iter().flatten().cloned());
    available.dedup();
    Err(EmbedError::NoSuchDefault {
        language: tag.as_str().to_owned(),
        available,
    })
}

/// The cues that start before the video ends, and how many do not.
pub(crate) fn within(cues: &[TextCue], end_ms: i64) -> (&[TextCue], usize) {
    let kept = if end_ms > 0 {
        cues.partition_point(|c| c.start < end_ms)
    } else {
        cues.len()
    };
    (&cues[..kept], cues.len() - kept)
}
