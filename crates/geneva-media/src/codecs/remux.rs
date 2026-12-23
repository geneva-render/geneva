//! Copying a file's streams packet by packet into another container, with
//! subtitle tracks added: what [`crate::embed`] does when the source's
//! index cannot simply be extended.

use std::collections::{HashMap, VecDeque};
use std::path::Path;

use ffmpeg_next::codec::{self, Id};
use ffmpeg_next::format::context::{Input, Output};
use ffmpeg_next::format::stream::{Disposition, Stream};
use ffmpeg_next::media::Type;
use ffmpeg_next::{Dictionary, Packet, Rational, Rescale};
use geneva_timeline::Ratio;

use super::copy::file_zero;
use super::probe::ts_to_secs;
use super::{ffi, init, read_packet};
use crate::embed::matroska::{self, Label};
use crate::embed::text::{self, TextCue};
use crate::embed::{
    ByteProgress, CopiedStream, EmbedContainer, EmbedError, EmbedJob, EmbedReport, EmbedTrack,
    LanguageTag, WrittenTrack, choose_default, movie, within,
};

/// Cue times are in milliseconds.
const MILLIS: Rational = Rational(1, 1000);

/// What happens to a stream of the source.
enum Fate {
    /// Its packets go to this stream of the output.
    Copy(usize),
    /// It is timed text, and goes to this stream as SubRip.
    ToSubrip(usize),
    /// Its cues are gathered into this kept track, written with the new
    /// ones once the media is.
    Gather(usize),
    /// It is left out.
    Leave,
}

/// Makes the job's file.
pub fn embed(job: &EmbedJob, progress: ByteProgress) -> Result<EmbedReport, EmbedError> {
    init();
    let mut input = ffmpeg_next::format::input(&job.input).map_err(|e| EmbedError::Source {
        path: job.input.clone(),
        reason: e.to_string(),
    })?;
    let plan = Plan::new(&input, job)?;
    let result = plan.write(&mut input, job, progress);
    if matches!(result, Err(EmbedError::Write { .. } | EmbedError::Text(_))) {
        let _ = std::fs::remove_file(&job.output);
    }
    result
}

/// The name a codec goes by in reports.
fn codec_name(id: Id) -> String {
    match id {
        Id::BIN_DATA | Id::None => "data".to_owned(),
        id if format!("{id:?}").starts_with("PCM_") => "pcm".to_owned(),
        id => format!("{id:?}").to_ascii_lowercase(),
    }
}

fn kind_name(kind: Type) -> &'static str {
    match kind {
        Type::Video => "video",
        Type::Audio => "audio",
        Type::Subtitle => "subtitle",
        _ => "data",
    }
}

/// Whether a container takes a stream of video or audio as it is.
fn carries(container: EmbedContainer, id: Id) -> bool {
    let name = match container {
        EmbedContainer::Mp4 | EmbedContainer::M4v => c"mp4",
        EmbedContainer::Mov => c"mov",
        EmbedContainer::Mkv => c"matroska",
    };
    let mpeg4 = matches!(container, EmbedContainer::Mp4 | EmbedContainer::M4v);
    // What the muxer has a code for and refuses to write.
    if container == EmbedContainer::Mov
        && matches!(
            id,
            Id::VP8 | Id::VP9 | Id::AV1 | Id::OPUS | Id::FLAC | Id::TRUEHD
        )
    {
        return false;
    }
    // The muxer would write these into MP4 in forms next to nothing plays.
    if mpeg4
        && (format!("{id:?}").starts_with("PCM_")
            || matches!(
                id,
                Id::TRUEHD | Id::DTS | Id::MPEG2VIDEO | Id::MPEG1VIDEO | Id::PNG
            ))
    {
        return false;
    }
    ffi::muxer_knows(name, id)
}

/// Text a cue can be read from.
fn is_text(id: Id) -> bool {
    matches!(id, Id::SUBRIP | Id::TEXT | Id::WEBVTT | Id::MOV_TEXT)
}

/// The source's streams sorted out, before anything is written.
struct Plan {
    fates: Vec<FatePlan>,
    dropped: Vec<String>,
    /// Which of the subtitle tracks, the source's first, is on.
    default: Option<usize>,
    /// The source's subtitle tracks that stay, by language and name.
    kept: Vec<Kept>,
    /// Where cue time 0 is.
    zero: Ratio,
    /// The source's end on the cues' clock, in milliseconds.
    end_ms: i64,
    duration: f64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FatePlan {
    Copy,
    /// The subtitle track kept as the nth of [`Plan::kept`].
    Keep(usize),
    Leave,
}

struct Kept {
    language: Option<String>,
    name: Option<String>,
    disposition: Disposition,
    codec: Id,
}

impl Plan {
    fn new(input: &Input, job: &EmbedJob) -> Result<Self, EmbedError> {
        let mkv = job.container == EmbedContainer::Mkv;
        let mut dropped = Vec::new();
        let mut fates = Vec::new();
        let mut kept: Vec<Kept> = Vec::new();
        let tags = source_languages(input, &job.input);
        for stream in input.streams() {
            let params = stream.parameters();
            let (kind, id) = (params.medium(), params.id());
            let described = || {
                format!(
                    "stream {} ({}, {})",
                    stream.index(),
                    kind_name(kind),
                    codec_name(id)
                )
            };
            let fate = match kind {
                Type::Video if stream.disposition().contains(Disposition::ATTACHED_PIC) => {
                    dropped.push(format!("stream {} (cover picture)", stream.index()));
                    FatePlan::Leave
                }
                Type::Video | Type::Audio => {
                    if !carries(job.container, id) {
                        return Err(not_carried(input, job.container, &described()));
                    }
                    FatePlan::Copy
                }
                Type::Subtitle if job.drop_source_subtitles => FatePlan::Leave,
                Type::Subtitle if is_text(id) || (mkv && carries(job.container, id)) => {
                    let metadata = stream.metadata();
                    kept.push(Kept {
                        language: tags
                            .get(&stream.index())
                            .cloned()
                            .or_else(|| metadata.get("language").map(str::to_owned))
                            .filter(|l| l != "und"),
                        name: metadata.get("title").map(str::to_owned),
                        disposition: stream.disposition(),
                        codec: id,
                    });
                    FatePlan::Keep(kept.len() - 1)
                }
                Type::Attachment if mkv => FatePlan::Copy,
                // A chapter list read as a track, which the chapters are
                // written from.
                Type::Data if id == Id::BIN_DATA && input.nb_chapters() > 0 => FatePlan::Leave,
                // MP4 and QuickTime get theirs back from the start time
                // code the demuxer notes on the picture's stream.
                Type::Data if &ffi::codec_tag(&params) == b"tmcd" => {
                    if mkv {
                        dropped.push(format!(
                            "stream {} (timecode); its first timecode is kept as a tag",
                            stream.index()
                        ));
                    }
                    FatePlan::Leave
                }
                _ => {
                    dropped.push(described());
                    FatePlan::Leave
                }
            };
            fates.push(fate);
        }
        if !fates.contains(&FatePlan::Copy) {
            return Err(EmbedError::Source {
                path: job.input.clone(),
                reason: "it has no video or audio stream".to_owned(),
            });
        }
        let languages: Vec<Option<String>> = kept.iter().map(|k| k.language.clone()).collect();
        let default = choose_default(&job.default, &languages, &job.tracks)?;
        let zero = file_zero(input);
        let duration = input.duration().max(0) as f64 / f64::from(ffmpeg_next::ffi::AV_TIME_BASE);
        let end_ms = ((duration - zero.to_f64().max(0.0)) * 1000.0).round() as i64;
        Ok(Self {
            fates,
            dropped,
            default,
            kept,
            zero,
            end_ms: end_ms.max(0),
            duration,
        })
    }

    fn write(
        self,
        input: &mut Input,
        job: &EmbedJob,
        progress: ByteProgress,
    ) -> Result<EmbedReport, EmbedError> {
        let failed = |e: ffmpeg_next::Error| EmbedError::Write {
            path: job.output.clone(),
            reason: e.to_string(),
        };
        let mkv = job.container == EmbedContainer::Mkv;
        let mut report = EmbedReport {
            dropped: self.dropped.clone(),
            duration: self.duration,
            ..EmbedReport::default()
        };
        let early = Early::read(input, &self.fates).map_err(|e| EmbedError::Source {
            path: job.input.clone(),
            reason: e.to_string(),
        })?;
        // Matroska has no edit list: a packet from before time zero can
        // only be held by moving everything else later.
        let lead = if mkv { early.lead } else { Ratio::ZERO };
        if lead.to_f64() > 0.1 {
            report.dropped.push(format!(
                "the edit list that hides the first {:.2} s of the media, which players of .mkv will show",
                lead.to_f64()
            ));
        }
        let format = if mkv {
            "matroska"
        } else if job.container == EmbedContainer::Mov {
            "mov"
        } else {
            "mp4"
        };
        let mut output = ffmpeg_next::format::output_as(&job.output, format).map_err(failed)?;
        let mut labels: Vec<Label> = Vec::new();
        let mut fates: Vec<Fate> = Vec::new();
        for (stream, fate) in input.streams().zip(&self.fates) {
            fates.push(match *fate {
                FatePlan::Copy => {
                    Fate::Copy(add_copy(&mut output, input, &stream, mkv).map_err(failed)?)
                }
                FatePlan::Keep(k) if !mkv => Fate::Gather(k),
                FatePlan::Keep(k) => {
                    let kept = &self.kept[k];
                    let mut disposition = kept.disposition;
                    disposition.set(Disposition::DEFAULT, self.default == Some(k));
                    if kept.codec == Id::MOV_TEXT {
                        let label = label(kept.language.as_deref(), kept.name.as_deref());
                        Fate::ToSubrip(
                            add_text(&mut output, &mut labels, label, disposition)
                                .map_err(failed)?,
                        )
                    } else {
                        let index = add_copy(&mut output, input, &stream, mkv).map_err(failed)?;
                        let mut stream = output.stream_mut(index).expect("just added");
                        ffi::set_disposition(&mut stream, disposition);
                        Fate::Copy(index)
                    }
                }
                FatePlan::Leave => Fate::Leave,
            });
        }

        let mut cues = Pending {
            tracks: Vec::new(),
            // The cues' clock starts at the first frame, wherever that lands.
            shift: self.zero + lead,
        };
        if mkv {
            for (i, track) in job.tracks.iter().enumerate() {
                let on = self.default == Some(self.kept.len() + i);
                let mut disposition = Disposition::empty();
                disposition.set(Disposition::DEFAULT, on);
                disposition.set(Disposition::HEARING_IMPAIRED, track.hearing_impaired);
                disposition.set(Disposition::FORCED, track.forced);
                let label = Label {
                    language: track.language.as_str().to_owned(),
                    name: track.name.clone(),
                };
                let index =
                    add_text(&mut output, &mut labels, label, disposition).map_err(failed)?;
                let (shown, after_end) = within(&track.cues, self.end_ms);
                cues.tracks.push((index, shown.iter().cloned().collect()));
                report.tracks.push(WrittenTrack {
                    index,
                    default: on,
                    cues: shown.len(),
                    samples: shown.len(),
                    overlapping: 0,
                    after_end,
                });
            }
        }
        report.streams = output
            .streams()
            .filter(|s| !report.tracks.iter().any(|t| t.index == s.index()))
            .map(|s| CopiedStream {
                index: s.index(),
                kind: kind_name(s.parameters().medium()),
                codec: codec_name(s.parameters().id()),
            })
            .collect();
        copy_metadata(input, &mut output, lead).map_err(failed)?;
        let mut options = Dictionary::new();
        // Dolby Vision's configuration counts as an extension of both.
        options.set("strict", "unofficial");
        if mkv {
            // Every time is moved by `lead` here instead.
            options.set("avoid_negative_ts", "disabled");
        } else {
            // Edit lists count in the movie's timescale, a thousandth by
            // default, which would round where the picture starts.
            let scale = input
                .streams()
                .zip(&self.fates)
                .filter(|(_, f)| **f == FatePlan::Copy)
                .map(|(s, _)| s.time_base().denominator())
                .find(|d| (1000..=1_000_000).contains(d))
                .unwrap_or(1000);
            options.set("movie_timescale", &scale.to_string());
        }
        output.write_header_with(options).map_err(failed)?;

        let mut route = Route {
            fates,
            cues,
            lead,
            early: early.packets,
        };
        let gathered = self.copy_packets(input, &mut output, job, &mut route, progress)?;
        output.write_trailer().map_err(failed)?;
        ffi::close_output_file(&mut output);
        drop(output);

        if mkv {
            matroska::write_labels(&job.output, &labels).map_err(|e| EmbedError::Write {
                path: job.output.clone(),
                reason: e.to_string(),
            })?;
            return Ok(report);
        }
        let mut tracks: Vec<EmbedTrack> = self
            .kept
            .iter()
            .zip(gathered)
            .map(|(kept, cues)| EmbedTrack {
                language: tag(kept.language.as_deref()),
                name: kept.name.clone(),
                hearing_impaired: kept.disposition.contains(Disposition::HEARING_IMPAIRED),
                forced: kept.disposition.contains(Disposition::FORCED),
                cues,
            })
            .collect();
        tracks.extend(job.tracks.iter().cloned());
        let mut done = movie::finish_in_place(
            &job.output,
            job.container,
            &tracks,
            self.default,
            job.memory_budget,
        )?;
        done.dropped = self.dropped;
        let added = done.tracks.split_off(self.kept.len());
        done.streams
            .extend(done.tracks.iter().map(|t| CopiedStream {
                index: t.index,
                kind: "subtitle",
                codec: "mov_text".to_owned(),
            }));
        done.tracks = added;
        Ok(done)
    }

    /// Copies the packets in the order the source has them, and puts each
    /// cue in once the media has reached it. Returns the cues of the
    /// tracks being gathered.
    fn copy_packets(
        &self,
        input: &mut Input,
        output: &mut Output,
        job: &EmbedJob,
        route: &mut Route,
        progress: ByteProgress,
    ) -> Result<Vec<Vec<TextCue>>, EmbedError> {
        let failed = |e: ffmpeg_next::Error| EmbedError::Write {
            path: job.output.clone(),
            reason: e.to_string(),
        };
        let total = std::fs::metadata(&job.input).map_or(0, |m| m.len());
        let mut gathered: Vec<Vec<TextCue>> = self.kept.iter().map(|_| Vec::new()).collect();
        // Matroska rounds to the millisecond, so packets of 1024 samples
        // come 21, 21 and 22 ms apart; MP4 would keep that unevenness.
        let uneven =
            job.container != EmbedContainer::Mkv && input.format().name().contains("matroska");
        let mut clocks: HashMap<usize, StreamClock> = input
            .streams()
            .map(|s| (s.index(), StreamClock::new(&s, uneven)))
            .collect();
        let zero_ms = millis(self.zero);
        let Route {
            fates,
            cues,
            lead,
            early,
        } = route;
        let lead = *lead;
        let mut packet = Packet::empty();
        loop {
            let next = match early.pop_front() {
                Some(p) => {
                    packet = p;
                    Ok(())
                }
                None => read_packet(&mut packet, input),
            };
            match next {
                Ok(()) => {}
                Err(ffmpeg_next::Error::Eof) => break,
                Err(e) => {
                    // What was written so far looks whole and is not.
                    let _ = std::fs::remove_file(&job.output);
                    return Err(EmbedError::Source {
                        path: job.input.clone(),
                        reason: e.to_string(),
                    });
                }
            }
            if let Ok(at) = u64::try_from(packet.position()) {
                progress(at.min(total), total);
            }
            let from = packet.stream();
            // A stream that turned up after the header was read.
            let (Some(fate), Some(clock)) = (fates.get(from), clocks.get_mut(&from)) else {
                continue;
            };
            let tb = clock.time_base;
            let time = packet
                .pts()
                .or(packet.dts())
                .map_or(Ratio::ZERO, |t| ts_to_secs(t, tb));
            let span = || {
                let start = millis(time);
                (start, start + millis(ts_to_secs(packet.duration(), tb)))
            };
            match *fate {
                Fate::Leave => {}
                Fate::Gather(k) => {
                    let (start, end) = span();
                    let data = packet.data().unwrap_or(&[]);
                    let cue = read_cue(self.kept[k].codec, data, start - zero_ms, end - zero_ms);
                    gathered[k].extend(cue.filter(|c| c.end > c.start));
                }
                Fate::ToSubrip(to) => {
                    let (start, end) = span();
                    let data = packet.data().unwrap_or(&[]);
                    if let Some(cue) = text::read_timed_text(data, start, end) {
                        write_cue(output, to, &cue, millis(lead)).map_err(failed)?;
                    }
                }
                Fate::Copy(to) => {
                    cues.write_until(output, time + lead).map_err(failed)?;
                    for ready in clock.settle(std::mem::replace(&mut packet, Packet::empty())) {
                        write_packet(output, ready, clock, to, lead).map_err(failed)?;
                    }
                }
            }
        }
        for (from, fate) in fates.iter().enumerate() {
            let (Fate::Copy(to), Some(clock)) = (fate, clocks.get_mut(&from)) else {
                continue;
            };
            for ready in clock.rest() {
                write_packet(output, ready, clock, *to, lead).map_err(failed)?;
            }
        }
        cues.finish(output).map_err(failed)?;
        for track in &mut gathered {
            track.sort_by_key(|c| c.start);
        }
        Ok(gathered)
    }
}
/// Copies the file's tags and its chapters, moved by `lead`.
fn copy_metadata(
    input: &Input,
    output: &mut Output,
    lead: Ratio,
) -> Result<(), ffmpeg_next::Error> {
    let mut metadata = Dictionary::new();
    for (key, value) in input.metadata().iter() {
        // The brands describe the source's own container.
        if !matches!(key, "major_brand" | "minor_version" | "compatible_brands") {
            metadata.set(key, value);
        }
    }
    output.set_metadata(metadata);
    for (i, chapter) in input.chapters().enumerate() {
        let tb = chapter.time_base();
        let lead = (lead.to_f64() / f64::from(tb)).round() as i64;
        let title = chapter.metadata().get("title").unwrap_or("").to_owned();
        let (start, end) = (chapter.start() + lead, chapter.end() + lead);
        output.add_chapter(i as i64 + 1, tb, start, end.max(start), title)?;
    }
    Ok(())
}

/// Where everything goes while the packets are copied.
struct Route {
    /// By stream of the source.
    fates: Vec<Fate>,
    cues: Pending,
    /// How far every time is moved.
    lead: Ratio,
    /// Packets already read.
    early: VecDeque<Packet>,
}

/// The packets read ahead to learn when each stream starts.
struct Early {
    packets: VecDeque<Packet>,
    /// How long before time zero the earliest starts, past what its
    /// decoder is told to discard.
    lead: Ratio,
}

impl Early {
    /// Reads until every copied stream has shown a packet, within bounds
    /// that hold for any picture size.
    fn read(input: &mut Input, fates: &[FatePlan]) -> Result<Self, ffmpeg_next::Error> {
        const MOST_BYTES: usize = 32 << 20;
        const MOST_PACKETS: usize = 512;
        // The streams to wait for, with their time base and priming.
        let mut unseen: Vec<bool> = Vec::new();
        let mut starts: Vec<(Rational, Ratio)> = Vec::new();
        for (stream, fate) in input.streams().zip(fates) {
            let params = stream.parameters();
            let audio = params.medium() == Type::Audio;
            unseen.push(*fate == FatePlan::Copy && (audio || params.medium() == Type::Video));
            let framing = ffi::audio_framing(&params);
            starts.push((
                stream.time_base(),
                if audio && framing.rate > 0 {
                    Ratio::new(i64::from(framing.padding), i64::from(framing.rate))
                } else {
                    Ratio::ZERO
                },
            ));
        }
        let mut packets = VecDeque::new();
        let mut earliest = Ratio::ZERO;
        let mut bytes = 0;
        while unseen.contains(&true) && bytes < MOST_BYTES && packets.len() < MOST_PACKETS {
            let mut packet = Packet::empty();
            match read_packet(&mut packet, input) {
                Ok(()) => {}
                Err(ffmpeg_next::Error::Eof) => break,
                Err(e) => return Err(e),
            }
            let from = packet.stream();
            if fates.get(from) == Some(&FatePlan::Copy) {
                unseen[from] = false;
                let (tb, padding) = starts[from];
                if let Some(time) = packet.pts() {
                    earliest = earliest.min(ts_to_secs(time, tb) + padding);
                }
            }
            bytes += packet.size();
            packets.push_back(packet);
        }
        // Priming rounded to the container's millisecond is not a lead.
        let lead = if earliest > Ratio::new(-1, 500) {
            Ratio::ZERO
        } else {
            Ratio::ZERO - earliest
        };
        Ok(Self { packets, lead })
    }
}

fn write_packet(
    output: &mut Output,
    mut packet: Packet,
    clock: &StreamClock,
    to: usize,
    lead: Ratio,
) -> Result<(), ffmpeg_next::Error> {
    let lead = (lead.to_f64() / f64::from(clock.time_base)).round() as i64;
    packet.set_pts(packet.pts().map(|t| t + lead));
    packet.set_dts(packet.dts().map(|t| t + lead));
    let tb = output.stream(to).expect("stream added").time_base();
    packet.rescale_ts(clock.time_base, tb);
    packet.set_stream(to);
    packet.set_position(-1);
    packet.write(output).map(|_| ())
}

/// The error for a stream the container does not take, naming one that
/// takes them all.
fn not_carried(input: &Input, container: EmbedContainer, stream: &str) -> EmbedError {
    let all = |c: &EmbedContainer| {
        input
            .streams()
            .map(|s| s.parameters())
            .filter(|p| matches!(p.medium(), Type::Video | Type::Audio))
            .all(|p| carries(*c, p.id()))
    };
    EmbedError::NotCarried {
        message: format!("{stream} cannot go into {}", container.extension()),
        suggest: [
            EmbedContainer::Mp4,
            EmbedContainer::Mov,
            EmbedContainer::Mkv,
        ]
        .iter()
        .find(|c| all(c))
        .map(|c| c.extension()),
    }
}

/// The full language tags the source has and the library does not read,
/// by stream.
fn source_languages(input: &Input, path: &Path) -> HashMap<usize, String> {
    if !input.format().name().contains("matroska") {
        return HashMap::new();
    }
    let tracks = matroska::languages(path).unwrap_or_default();
    // Streams stand for tracks in order; the attachments come after them.
    let streams: Vec<usize> = input
        .streams()
        .filter(|s| {
            s.parameters().medium() != Type::Attachment
                && !s.disposition().contains(Disposition::ATTACHED_PIC)
        })
        .map(|s| s.index())
        .collect();
    if streams.len() != tracks.len() {
        return HashMap::new();
    }
    streams
        .into_iter()
        .zip(tracks)
        .filter_map(|(i, t)| Some((i, t?)))
        .collect()
}

fn tag(language: Option<&str>) -> LanguageTag {
    language
        .and_then(|l| LanguageTag::parse(l).ok())
        .unwrap_or_else(LanguageTag::undetermined)
}

fn label(language: Option<&str>, name: Option<&str>) -> Label {
    Label {
        language: tag(language).as_str().to_owned(),
        name: name.map(str::to_owned),
    }
}

fn millis(t: Ratio) -> i64 {
    (t * Ratio::from_int(1000)).round()
}

/// Adds a stream with the parameters, marks and metadata of `from`.
fn add_copy(
    output: &mut Output,
    input: &Input,
    from: &Stream,
    mkv: bool,
) -> Result<usize, ffmpeg_next::Error> {
    let mut params = from.parameters();
    let tag = ffi::codec_tag(&params);
    ffi::clear_codec_tag(&mut params);
    if params.id() == Id::HEVC && !mkv {
        // Apple's players only take HEVC under the code that says its
        // parameter sets are in the header, where Matroska keeps them.
        let own = input.format().name().contains("mp4") && matches!(&tag, b"hev1" | b"hvc1");
        ffi::set_codec_tag(&mut params, if own { tag } else { *b"hvc1" });
    }
    let mut stream = output.add_stream_with(&codec::context::Context::new())?;
    stream.set_parameters(params);
    stream.set_time_base(from.time_base());
    stream.set_avg_frame_rate(from.avg_frame_rate());
    stream.set_rate(from.rate());
    stream.set_metadata(from.metadata().to_owned());
    ffi::copy_pixel_shape(&mut stream, from);
    ffi::set_disposition(&mut stream, from.disposition());
    Ok(stream.index())
}

/// Adds a SubRip stream, to be labelled once the file is written.
fn add_text(
    output: &mut Output,
    labels: &mut Vec<Label>,
    label: Label,
    disposition: Disposition,
) -> Result<usize, ffmpeg_next::Error> {
    let mut stream = output.add_stream_with(&ffi::subtitle_context(Id::SUBRIP))?;
    stream.set_time_base(MILLIS);
    let mut metadata = Dictionary::new();
    metadata.set("title", &label.placeholder(labels.len()));
    metadata.set("language", &tag(Some(&label.language)).iso639_2(true));
    stream.set_metadata(metadata);
    ffi::set_disposition(&mut stream, disposition);
    labels.push(label);
    Ok(stream.index())
}

/// Reads a packet of a source's text track.
fn read_cue(id: Id, data: &[u8], start: i64, end: i64) -> Option<TextCue> {
    if id == Id::MOV_TEXT {
        return text::read_timed_text(data, start, end);
    }
    let cue = text::read_block(&String::from_utf8_lossy(data), id == Id::WEBVTT);
    (!cue.0.trim().is_empty()).then_some(TextCue {
        start,
        end,
        text: cue.0,
        spans: cue.1,
    })
}

fn write_cue(
    output: &mut Output,
    to: usize,
    cue: &TextCue,
    shift: i64,
) -> Result<(), ffmpeg_next::Error> {
    // A cue from before the first picture packet starts where time does.
    let (start, end) = ((cue.start + shift).max(0), cue.end + shift);
    if end <= start {
        return Ok(());
    }
    let mut packet = Packet::copy(text::subrip_text(cue).as_bytes());
    packet.set_pts(Some(start));
    packet.set_dts(Some(start));
    packet.set_duration(end - start);
    packet.set_flags(codec::packet::Flags::KEY);
    let tb = output.stream(to).expect("stream added").time_base();
    packet.rescale_ts(MILLIS, tb);
    packet.set_stream(to);
    packet.write(output).map(|_| ())
}

/// The new tracks' cues that are still to be written.
struct Pending {
    tracks: Vec<(usize, VecDeque<TextCue>)>,
    /// From the cues' clock to the output's.
    shift: Ratio,
}

impl Pending {
    fn write_until(&mut self, output: &mut Output, time: Ratio) -> Result<(), ffmpeg_next::Error> {
        let shift = millis(self.shift);
        let now = millis(time);
        for (to, cues) in &mut self.tracks {
            while cues.front().is_some_and(|c| c.start + shift <= now) {
                let cue = cues.pop_front().expect("checked");
                write_cue(output, *to, &cue, shift)?;
            }
        }
        Ok(())
    }

    fn finish(&mut self, output: &mut Output) -> Result<(), ffmpeg_next::Error> {
        self.write_until(output, Ratio::from_int(i64::from(i32::MAX)))
    }
}

/// Puts right what a container that stores rounded times, or only
/// presentation times, leaves out of its packets.
struct StreamClock {
    time_base: Rational,
    /// Video packets whose decode time the demuxer does not know yet.
    waiting: Vec<Packet>,
    last_dts: Option<i64>,
    /// For audio in packets of one length: that length and the sample
    /// rate, with the source's coarser time base.
    fixed: Option<(i64, Rational)>,
    next: Option<i64>,
}

/// Packets held for a decode time before it is given up on.
const MOST_WAITING: usize = 64;

impl StreamClock {
    fn new(stream: &Stream, uneven: bool) -> Self {
        let params = stream.parameters();
        let tb = stream.time_base();
        let ffi::AudioFraming { samples, rate, .. } = ffi::audio_framing(&params);
        let coarse = uneven
            && params.medium() == Type::Audio
            && samples > 0
            && rate > 0
            && f64::from(tb) > 1.0 / f64::from(rate);
        let fixed = coarse.then(|| (i64::from(samples), tb));
        Self {
            time_base: if coarse { Rational(1, rate as i32) } else { tb },
            waiting: Vec::new(),
            last_dts: None,
            fixed,
            next: None,
        }
    }

    /// Takes a packet and returns those whose times are settled.
    fn settle(&mut self, mut packet: Packet) -> Vec<Packet> {
        if let Some((samples, tb)) = self.fixed {
            let to = self.time_base;
            let tick = 1.rescale(tb, to).max(1);
            packet.rescale_ts(tb, to);
            let given = packet.pts().or(packet.dts());
            let time = match (given, self.next) {
                (Some(t), Some(next)) if (t - next).abs() <= tick => Some(next),
                (t, next) => t.or(next),
            };
            packet.set_pts(time);
            packet.set_dts(time);
            packet.set_duration(samples);
            self.next = time.map(|t| t + samples);
            return vec![packet];
        }
        let known = packet.dts();
        self.waiting.push(packet);
        match known {
            Some(dts) => self.release(dts),
            None if self.waiting.len() >= MOST_WAITING => self.rest(),
            None => Vec::new(),
        }
    }

    /// Gives the packets that waited decode times ahead of `dts`, the
    /// last one's, a frame apart.
    fn release(&mut self, dts: i64) -> Vec<Packet> {
        let count = self.waiting.len() as i64;
        let mut out = std::mem::take(&mut self.waiting);
        for (i, packet) in out.iter_mut().enumerate() {
            let step = packet.duration().max(1);
            let mut time = dts - (count - 1 - i as i64) * step;
            if let Some(last) = self.last_dts {
                time = time.max(last + 1);
            }
            packet.set_dts(Some(time));
            if packet.pts().is_none() {
                packet.set_pts(Some(time));
            }
            self.last_dts = Some(time);
        }
        out
    }

    /// Whatever still waits, with the earliest times that work.
    fn rest(&mut self) -> Vec<Packet> {
        let earliest = self.waiting.iter().filter_map(Packet::pts).min();
        let last = self.last_dts;
        match (earliest, self.waiting.last()) {
            (Some(first), Some(end)) => {
                let step = end.duration().max(1);
                let count = self.waiting.len() as i64;
                self.release(last.map_or(first, |l| l + step) + (count - 1) * step)
            }
            _ => Vec::new(),
        }
    }
}
