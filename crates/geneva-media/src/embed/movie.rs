//! MP4 and QuickTime files: finding the index, adding timed text tracks to
//! it, and writing it ahead of the media data.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use super::bmff::{self, Flavor, FourCc, Header, Node, Track};
use super::text::{self, Flattened};
use super::{
    ByteProgress, CopiedStream, EmbedContainer, EmbedError, EmbedJob, EmbedReport, EmbedTrack,
    WrittenTrack, choose_default, within,
};

/// A box at the top level of a file.
#[derive(Debug, Clone, Copy)]
struct Extent {
    kind: FourCc,
    /// Where the box starts, its header included.
    start: u64,
    /// Where it ends as its header says, which in a file cut short is
    /// past the file's end.
    end: u64,
}

/// How a file is laid out.
pub enum Layout {
    /// MP4 or QuickTime with a whole index.
    Movie(Box<Movie>),
    /// Anything else, fragmented files and compressed indexes included.
    Other,
}

/// An MP4 or QuickTime file's parts.
pub struct Movie {
    boxes: Vec<Extent>,
    ftyp: Option<Vec<u8>>,
    moov: Vec<u8>,
    flavor: Flavor,
    /// The file's real length.
    length: u64,
}

/// Boxes a file of this kind may start with.
const FIRST: [&FourCc; 9] = [
    b"ftyp", b"moov", b"mdat", b"free", b"skip", b"wide", b"pnot", b"uuid", b"styp",
];

impl Layout {
    /// Reads the boxes at the top level, and the index whole.
    pub fn read(mut file: &File) -> io::Result<Self> {
        let length = file.metadata()?.len();
        let mut boxes: Vec<Extent> = Vec::new();
        let mut ftyp = None;
        let mut moov = None;
        let mut at = 0;
        while at + 8 <= length {
            file.seek(SeekFrom::Start(at))?;
            let mut head = [0u8; 16];
            let got = length.min(at + 16) - at;
            file.read_exact(&mut head[..got as usize])?;
            let kind = [head[4], head[5], head[6], head[7]];
            if boxes.is_empty() && !FIRST.contains(&&kind) {
                return Ok(Self::Other);
            }
            let (header, size) = match bmff::number(&head, 0, 4).unwrap_or(0) {
                0 => (8, length - at),
                1 => (16, bmff::number(&head, 8, 8).unwrap_or(0)),
                n => (8, n),
            };
            if size < header {
                // Padding or damage after the last box; players stop here.
                break;
            }
            let end = at.saturating_add(size);
            match &kind {
                b"moof" => return Ok(Self::Other),
                b"moov" | b"ftyp" if end <= length => {
                    file.seek(SeekFrom::Start(at + header))?;
                    let mut body = vec![0; (size - header) as usize];
                    file.read_exact(&mut body)?;
                    if &kind == b"moov" {
                        moov = moov.or(Some(body));
                    } else {
                        ftyp = ftyp.or(Some(body));
                    }
                }
                _ => {}
            }
            boxes.push(Extent {
                kind,
                start: at,
                end,
            });
            at = end;
        }
        let Some(moov) = moov else {
            return Ok(Self::Other);
        };
        let (inside, _) = bmff::split(&moov);
        if inside.iter().any(|(k, _)| k == b"cmov" || k == b"mvex")
            || !inside.iter().any(|(k, _)| k == b"mvhd")
        {
            return Ok(Self::Other);
        }
        // Files from before MPEG-4 have no brand at all.
        let flavor = match &ftyp {
            Some(f) if !f.starts_with(b"qt  ") => Flavor::Mp4,
            _ => Flavor::Mov,
        };
        Ok(Self::Movie(Box::new(Movie {
            boxes,
            ftyp,
            moov,
            flavor,
            length,
        })))
    }
}

fn flavor_of(container: EmbedContainer) -> Flavor {
    match container {
        EmbedContainer::Mov => Flavor::Mov,
        _ => Flavor::Mp4,
    }
}

/// A `ftyp` for a file of `container`, given the one the source had when
/// it was of the same flavor.
fn brands(container: EmbedContainer, source: Option<&[u8]>) -> Vec<u8> {
    match (container, source) {
        (EmbedContainer::M4v, source) if source.is_none_or(|s| !s.starts_with(b"M4V")) => {
            let mut out = b"M4V \0\0\0\x01M4V ".to_vec();
            let compatible = source.map_or(&b"isommp42"[..], |s| s.get(8..).unwrap_or(&[]));
            out.extend_from_slice(compatible);
            out
        }
        (_, Some(source)) => source.to_vec(),
        (EmbedContainer::Mov, None) => b"qt  \0\0\x02\0qt  ".to_vec(),
        (_, None) => b"isom\0\0\x02\0isomiso2mp41".to_vec(),
    }
}

/// An index with the new tracks in it, not yet pointed at the media.
struct Built<'a> {
    moov: Node<'a>,
    /// The new tracks' samples, one track after the other.
    text: Vec<u8>,
    /// How many tracks, from the last, are new.
    added: usize,
    report: EmbedReport,
}

/// What building the index needs to know of the job.
struct Additions<'a> {
    tracks: &'a [EmbedTrack],
    /// Which of the subtitle tracks, the source's kept ones first, is on.
    default: Option<usize>,
    drop_source: bool,
    flavor: Flavor,
}

/// Adds tracks to an index.
fn add_tracks<'a>(mut moov: Node<'a>, add: &Additions) -> Result<Built<'a>, EmbedError> {
    let tracks = bmff::tracks(&moov);
    let mut report = EmbedReport::default();
    if add.drop_source {
        drop_subtitles(&mut moov, &tracks);
    }
    let mut tracks: Vec<Track> = tracks
        .into_iter()
        .filter(|t| !(add.drop_source && t.is_subtitle()))
        .collect();
    let group = subtitle_group(&tracks);
    let mut subtitles = 0;
    let traks = moov
        .boxes_mut()
        .into_iter()
        .flatten()
        .filter(|b| &b.kind == b"trak");
    for (trak, track) in traks.zip(&mut tracks) {
        if track.is_subtitle() {
            if let Some(tkhd) = trak.find_mut(&[b"tkhd"]) {
                set_selection(tkhd.bytes_mut(), group, add.default == Some(subtitles));
            }
            subtitles += 1;
        }
    }
    for (index, track) in tracks.iter().enumerate() {
        report.streams.push(CopiedStream {
            index,
            kind: kind_of(track),
            codec: codec_name(track),
        });
    }

    let clock = Clock::of(&moov, &tracks);
    report.duration = clock.duration as f64 / f64::from(clock.scale.max(1));
    let frame = main_track(&moov, &tracks, *b"vide")
        .and_then(bmff::shown_size)
        // A frame for the text to have a place in when there is no picture.
        .unwrap_or((1280, 720));
    let first_id = tracks.iter().map(|t| t.id).max().unwrap_or(0) + 1;
    let mut text = Vec::new();
    let mut made = Vec::new();
    for (i, track) in add.tracks.iter().enumerate() {
        let (cues, after_end) = within(&track.cues, clock.end_ms());
        let mut flat =
            text::flatten(cues, clock.zero_ms(), clock.length_ms()).map_err(EmbedError::Text)?;
        let on = add.default == Some(subtitles + i);
        report.tracks.push(WrittenTrack {
            index: tracks.len() + i,
            default: on,
            cues: cues.len(),
            samples: flat.samples.len(),
            overlapping: flat.overlapping,
            after_end,
        });
        let look = Look::for_frame(frame);
        for sample in &mut flat.samples {
            text::set_font_size(&mut sample.data, look.font_size);
        }
        let place = Place {
            id: first_id + i as u32,
            group,
            on,
            look,
            // Offsets from the start of the text for now.
            text_at: text.len() as u64,
        };
        made.push(track_box(track, &flat, &place, &clock, add.flavor));
        for sample in &flat.samples {
            text.extend_from_slice(&sample.data);
        }
    }
    let added = made.len();
    if let Some(boxes) = moov.boxes_mut() {
        let at = boxes
            .iter()
            .rposition(|b| &b.kind == b"trak")
            .map_or(boxes.len(), |i| i + 1);
        boxes.splice(at..at, made);
    }
    if let Some(mvhd) = moov.find_mut(&[b"mvhd"]) {
        // The next free track ID is the header's last field.
        let bytes = mvhd.bytes_mut();
        if let Some(at) = bytes.len().checked_sub(4) {
            bytes[at..].copy_from_slice(&(first_id + added as u32).to_be_bytes());
        }
    }
    Ok(Built {
        moov,
        text,
        added,
        report,
    })
}

/// Takes the subtitle tracks out, and the references other tracks make
/// to them.
fn drop_subtitles(moov: &mut Node, tracks: &[Track]) {
    let gone: Vec<u32> = tracks
        .iter()
        .filter(|t| t.is_subtitle())
        .map(|t| t.id)
        .collect();
    let Some(boxes) = moov.boxes_mut() else {
        return;
    };
    boxes.retain(|b| &b.kind != b"trak" || !gone.contains(&Header(b.field(&[b"tkhd"])).track_id()));
    for trak in boxes.iter_mut().filter(|b| &b.kind == b"trak") {
        let Some(refs) = trak.find_mut(&[b"tref"]).and_then(Node::boxes_mut) else {
            continue;
        };
        for list in refs.iter_mut() {
            let kept: Vec<u8> = list
                .bytes()
                .chunks_exact(4)
                .filter(|id| !gone.contains(&(bmff::number(id, 0, 4).unwrap_or(0) as u32)))
                .flatten()
                .copied()
                .collect();
            if kept.len() != list.bytes().len() {
                *list.bytes_mut() = kept;
            }
        }
        refs.retain(|list| !list.bytes().is_empty());
        if refs.is_empty() {
            if let Some(boxes) = trak.boxes_mut() {
                boxes.retain(|b| &b.kind != b"tref");
            }
        }
    }
}

/// The alternate group every subtitle track goes in: the one the source's
/// already share, or a number no other track uses.
fn subtitle_group(tracks: &[Track]) -> u16 {
    let taken = |g: u16| {
        tracks
            .iter()
            .any(|t| !t.is_subtitle() && t.alternate_group == g)
    };
    tracks
        .iter()
        .filter(|t| t.is_subtitle())
        .map(|t| t.alternate_group)
        .chain(2..u16::MAX)
        .find(|g| *g != 0 && !taken(*g))
        .unwrap_or(2)
}

/// Sets a track header's alternate group and whether the track is on.
fn set_selection(tkhd: &mut [u8], group: u16, on: bool) {
    let at = Header(tkhd).group_at();
    if let Some(field) = tkhd.get_mut(at..at + 2) {
        field.copy_from_slice(&group.to_be_bytes());
        tkhd[3] = (tkhd[3] & !1) | u8::from(on);
    }
}

/// The track of a kind that players show first: the first one that is on,
/// or the first there is.
fn main_track<'n, 'a>(
    moov: &'n Node<'a>,
    tracks: &[Track],
    handler: FourCc,
) -> Option<&'n Node<'a>> {
    let of_kind = |on: bool| {
        moov.boxes()
            .iter()
            .filter(|b| &b.kind == b"trak")
            .zip(tracks)
            .find(|(_, t)| t.handler == handler && (t.enabled || !on))
            .map(|(n, _)| n)
    };
    of_kind(true).or_else(|| of_kind(false))
}

/// The movie's time, which new tracks are laid on.
struct Clock {
    scale: u32,
    /// In the movie's timescale.
    duration: u64,
    /// When the first frame is shown, in seconds: where cue time 0 is.
    zero: f64,
}

impl Clock {
    fn of(moov: &Node, tracks: &[Track]) -> Self {
        let (scale, duration) = Header(moov.field(&[b"mvhd"])).time();
        let zero = main_track(moov, tracks, *b"vide")
            .or_else(|| main_track(moov, tracks, *b"soun"))
            .map_or(0.0, |t| bmff::first_shown(moov, t));
        Self {
            scale,
            duration,
            zero,
        }
    }

    fn zero_ms(&self) -> i64 {
        (self.zero * 1000.0).round() as i64
    }

    /// The movie's length in milliseconds.
    fn length_ms(&self) -> i64 {
        (self.duration as f64 * 1000.0 / f64::from(self.scale.max(1))).round() as i64
    }

    /// The movie's end on the cues' clock.
    fn end_ms(&self) -> i64 {
        match self.length_ms() {
            // Unknown.
            0 => 0,
            n => (n - self.zero_ms()).max(1),
        }
    }

    /// Milliseconds in the movie's timescale.
    fn ticks(&self, ms: i64) -> u64 {
        ((ms.max(0) as u128 * u128::from(self.scale) + 500) / 1000) as u64
    }
}

/// Where the text sits and how large it is.
#[derive(Clone, Copy)]
struct Look {
    /// The size of the box, and where its top is.
    width: u32,
    height: u32,
    top: u32,
    font_size: u8,
}

impl Look {
    /// The bottom fifth of the frame, with text at a twentieth of its
    /// height: two lines and a margin.
    fn for_frame((width, height): (u32, u32)) -> Self {
        let tall = (height / 5).max(1);
        Self {
            width: width.min(0xffff),
            height: tall.min(0xffff),
            top: height.saturating_sub(tall).min(0x7fff),
            font_size: (height / 20).clamp(8, 255) as u8,
        }
    }
}

/// Where a new track goes among the others.
struct Place {
    id: u32,
    group: u16,
    on: bool,
    look: Look,
    text_at: u64,
}

/// The new tracks' times are in milliseconds.
const SCALE: u32 = 1000;

/// Bytes put one after the other, for the boxes made here.
#[derive(Default)]
struct Bytes(Vec<u8>);

impl Bytes {
    fn u16(mut self, v: u16) -> Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn u32(mut self, v: u32) -> Self {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }
    fn raw(mut self, v: &[u8]) -> Self {
        self.0.extend_from_slice(v);
        self
    }
    /// A time field, wide in version 1.
    fn time(self, v: u64, version: u32) -> Self {
        if version == 1 {
            self.raw(&v.to_be_bytes())
        } else {
            self.u32(v as u32)
        }
    }
    fn node(self, kind: FourCc) -> Node<'static> {
        Node::made(kind, self.0)
    }
}

/// The version a header needs for a duration.
fn version_for(duration: u64) -> u32 {
    u32::from(duration >= u64::from(u32::MAX))
}

const IDENTITY: [u32; 9] = [0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000];

fn track_box(
    track: &EmbedTrack,
    flat: &Flattened,
    place: &Place,
    clock: &Clock,
    flavor: Flavor,
) -> Node<'static> {
    let length: i64 = flat.samples.iter().map(|s| s.duration).sum();
    let shown = clock.ticks(length);
    let version = version_for(shown);
    let look = place.look;
    let mut tkhd = Bytes::default()
        // In the movie, and on or off.
        .u32(version << 24 | 2 | u32::from(place.on))
        .time(0, version)
        .time(0, version)
        .u32(place.id)
        .u32(0)
        .time(shown, version)
        .raw(&[0; 8])
        .u16(0)
        .u16(place.group)
        .raw(&[0; 4]);
    let mut matrix = IDENTITY;
    matrix[7] = look.top << 16;
    for v in matrix {
        tkhd = tkhd.u32(v);
    }
    let tkhd = tkhd.u32(look.width << 16).u32(look.height << 16);

    let code = track.language.iso639_2(false);
    let packed = code
        .bytes()
        .fold(0u16, |p, b| (p << 5) | u16::from(b.wrapping_sub(0x60) & 31));
    let version = version_for(length as u64);
    let mut mdia = vec![
        Bytes::default()
            .u32(version << 24)
            .time(0, version)
            .time(0, version)
            .u32(SCALE)
            .time(length as u64, version)
            .u16(packed)
            .u16(0)
            .node(*b"mdhd"),
    ];
    if !track.language.is_undetermined() {
        mdia.push(
            Bytes::default()
                .u32(0)
                .raw(track.language.as_str().as_bytes())
                .raw(&[0])
                .node(*b"elng"),
        );
    }
    let name = track.name.as_deref().unwrap_or("SubtitleHandler");
    mdia.push(bmff::handler_box(*b"mhlr", *b"sbtl", name, flavor));
    let mut minf = vec![Bytes::default().u32(0).node(*b"nmhd")];
    if flavor == Flavor::Mov {
        minf.push(bmff::handler_box(*b"dhlr", *b"url ", "DataHandler", flavor));
    }
    let mut dref = vec![0, 0, 0, 0, 0, 0, 0, 1];
    Node::made(*b"url ", vec![0, 0, 0, 1]).write(&mut dref);
    minf.push(Node::group(*b"dinf", vec![Node::made(*b"dref", dref)]));
    minf.push(sample_table(track, flat, look, place.text_at));
    mdia.push(Node::group(*b"minf", minf));

    // One edit that shows all of it. Without a list, the demuxer in
    // ffmpeg may cut the last cue to the movie's length.
    let version = version_for(shown);
    let elst = Bytes::default()
        .u32(version << 24)
        .u32(1)
        .time(shown, version)
        .time(0, version)
        .u32(0x10000)
        .node(*b"elst");
    let mut boxes = vec![
        tkhd.node(*b"tkhd"),
        Node::group(*b"edts", vec![elst]),
        Node::group(*b"mdia", mdia),
    ];
    let udta = user_data(track);
    if !udta.is_empty() {
        boxes.push(Node::made(*b"udta", udta));
    }
    Node::group(*b"trak", boxes)
}

/// The name and the marks of a track: `name` as QuickTime stores it, a
/// `tagc` for each characteristic Apple players look for, and the MPEG
/// `kind` others do.
fn user_data(track: &EmbedTrack) -> Vec<u8> {
    let mut out = Vec::new();
    if let Some(name) = &track.name {
        Node::made(*b"name", name.as_bytes().to_vec()).write(&mut out);
    }
    let mut mark = |characteristics: &[&str], role: &str| {
        for c in characteristics {
            Node::made(*b"tagc", c.as_bytes().to_vec()).write(&mut out);
        }
        Bytes::default()
            .u32(0)
            .raw(b"urn:mpeg:dash:role:2011\0")
            .raw(role.as_bytes())
            .raw(&[0])
            .node(*b"kind")
            .write(&mut out);
    };
    if track.hearing_impaired {
        mark(
            &[
                "public.accessibility.transcribes-spoken-dialog",
                "public.accessibility.describes-music-and-sound",
            ],
            "caption",
        );
    }
    if track.forced {
        mark(&["public.subtitles.forced-only"], "forced-subtitle");
    }
    out
}

/// Every sample of the track is forced: shown whatever the viewer chose.
const ALL_SAMPLES_FORCED: u32 = 0x8000_0000 | 0x4000_0000;

fn sample_table(track: &EmbedTrack, flat: &Flattened, look: Look, text_at: u64) -> Node<'static> {
    const FONT: &[u8] = b"Arial";
    let ftab = Bytes::default()
        .u16(1)
        .u16(1)
        .raw(&[FONT.len() as u8])
        .raw(FONT)
        .node(*b"ftab");
    let mut entry = Bytes::default()
        .raw(&[0; 6])
        .u16(1)
        .u32(if track.forced { ALL_SAMPLES_FORCED } else { 0 })
        // Centred, at the bottom, on nothing.
        .raw(&[1, 0xff])
        .raw(&[0; 4])
        // The text box: top, left, bottom, right.
        .u16(0)
        .u16(0)
        .u16(look.height as u16)
        .u16(look.width as u16)
        // The style: every character, font 1, plain, white.
        .u16(0)
        .u16(0)
        .u16(1)
        .raw(&[0, look.font_size])
        .raw(&[255; 4])
        .0;
    ftab.write(&mut entry);
    let mut stsd = vec![0, 0, 0, 0, 0, 0, 0, 1];
    Node::made(*b"tx3g", entry).write(&mut stsd);

    let mut runs: Vec<(u32, u32)> = Vec::new();
    let mut sizes = Bytes::default()
        .u32(0)
        .u32(0)
        .u32(flat.samples.len() as u32);
    let mut chunks = Bytes::default().u32(0).u32(flat.samples.len() as u32);
    let mut at = text_at;
    for sample in &flat.samples {
        let duration = sample.duration as u32;
        match runs.last_mut() {
            Some((n, d)) if *d == duration => *n += 1,
            _ => runs.push((1, duration)),
        }
        sizes = sizes.u32(sample.data.len() as u32);
        chunks = chunks.u32(at as u32);
        at += sample.data.len() as u64;
    }
    let mut times = Bytes::default().u32(0).u32(runs.len() as u32);
    for (n, d) in runs {
        times = times.u32(n).u32(d);
    }
    // One sample to a chunk, so any player finds a cue without reading
    // its neighbours.
    let layout = Bytes::default().u32(0).u32(1).u32(1).u32(1).u32(1);
    Node::group(
        *b"stbl",
        vec![
            Node::made(*b"stsd", stsd),
            times.node(*b"stts"),
            layout.node(*b"stsc"),
            sizes.node(*b"stsz"),
            chunks.node(*b"stco"),
        ],
    )
}

/// The index and the text, written out: everything that goes between the
/// file's brand and its media data.
struct Front {
    bytes: Vec<u8>,
}

/// Points the index at where the media data will lie and writes it out.
/// `moved` gives each old position's distance from the end of the front,
/// and `total` is how much data follows it. `start` is where the front
/// itself begins.
fn lay_out(
    mut moov: Node,
    text: &[u8],
    added: usize,
    start: u64,
    total: u64,
    moved: &dyn Fn(u64) -> Option<u64>,
) -> Option<Front> {
    let traks = moov.boxes().iter().filter(|b| &b.kind == b"trak").count();
    let own = traks - added;
    // The front's size is known once it is known whether offsets take four
    // bytes or eight, so assume the larger to decide.
    let most = start + 2 * moov.size() + text.len() as u64 + total;
    let wide = most > u64::from(u32::MAX);
    for pass in [false, true] {
        // The first pass sizes the index, the second fills it in.
        let front = start + moov.size();
        let after = front + 8 + text.len() as u64;
        let from_text = |o: u64| Some(if pass { front + 8 + o } else { o });
        let from_media = |o: u64| {
            if pass {
                moved(o).map(|d| after + d)
            } else {
                Some(o)
            }
        };
        let traks = moov.boxes_mut()?.iter_mut().filter(|b| &b.kind == b"trak");
        for (i, trak) in traks.enumerate() {
            let to: &dyn Fn(u64) -> Option<u64> = if i < own { &from_media } else { &from_text };
            // A track with no sample table has nothing to point at.
            if trak.find(&[b"mdia", b"minf", b"stbl"]).is_some() {
                bmff::move_chunks(trak, wide, to)?;
            }
        }
    }
    let mut bytes = Vec::with_capacity((moov.size() + 8) as usize + text.len());
    moov.write(&mut bytes);
    bytes.extend_from_slice(&(text.len() as u32 + 8).to_be_bytes());
    bytes.extend_from_slice(b"mdat");
    bytes.extend_from_slice(text);
    Some(Front { bytes })
}

/// How much is copied between two progress reports.
const BLOCK: usize = 4 << 20;

/// The size of the copy buffer under a memory budget.
fn block_size(budget: Option<u64>) -> usize {
    budget.map_or(BLOCK, |b| (b / 16).clamp(64 << 10, BLOCK as u64) as usize)
}

/// Writes the source with the job's tracks added.
pub fn embed(
    input: &File,
    movie: &Movie,
    job: &EmbedJob,
    progress: ByteProgress,
) -> Result<EmbedReport, EmbedError> {
    let source = |reason: String| EmbedError::Source {
        path: job.input.clone(),
        reason,
    };
    // The index is held as read, as changed and as written.
    let index = movie.moov.len() as u64;
    if job
        .memory_budget
        .is_some_and(|b| index.saturating_mul(3) > b)
    {
        return Err(source(format!(
            "its index takes {} MB, which the memory budget has no room to rewrite",
            index >> 20
        )));
    }
    let flavor = flavor_of(job.container);
    let mut moov = Node::parse(*b"moov", &movie.moov);
    let tracks = bmff::tracks(&moov);
    if tracks.is_empty() {
        return Err(source("it has no tracks".to_owned()));
    }
    if flavor != movie.flavor {
        check_carried(&tracks, flavor)?;
        bmff::convert(&mut moov, flavor);
    }
    if let Some(i) = moov
        .boxes()
        .iter()
        .filter(|b| &b.kind == b"trak")
        .position(bmff::is_external)
    {
        return Err(source(format!("track {i} keeps its media in another file")));
    }
    let languages: Vec<Option<String>> = tracks
        .iter()
        .filter(|t| t.is_subtitle() && !job.drop_source_subtitles)
        .map(|t| t.language.clone())
        .collect();
    let additions = Additions {
        tracks: &job.tracks,
        default: choose_default(&job.default, &languages, &job.tracks)?,
        drop_source: job.drop_source_subtitles,
        flavor,
    };
    let built = add_tracks(moov, &additions)?;
    let mut report = built.report;

    // What follows the index: every other box, as it lies.
    let mut kept: Vec<Extent> = Vec::new();
    let mut media_cut = false;
    for b in &movie.boxes {
        match &b.kind {
            b"ftyp" | b"moov" | b"free" | b"skip" | b"wide" => {}
            // Its item locations are positions in the file it came from.
            b"meta" => report.dropped.push(
                "the file-level metadata box, which holds positions in the source".to_owned(),
            ),
            _ => {
                media_cut |= b.end > movie.length;
                kept.push(*b);
            }
        }
    }
    if media_cut {
        report
            .dropped
            .push("the end of the media data, which the source is missing as well".to_owned());
    }
    let total: u64 = kept.iter().map(|b| b.end - b.start).sum();
    let same = (flavor == movie.flavor)
        .then_some(movie.ftyp.as_deref())
        .flatten();
    let mut head = Vec::new();
    Node::made(*b"ftyp", brands(job.container, same)).write(&mut head);
    let front = lay_out(
        built.moov,
        &built.text,
        built.added,
        head.len() as u64,
        total,
        &|old| distance(&kept, old),
    )
    .ok_or_else(|| source("its index points outside the media data".to_owned()))?;
    head.extend_from_slice(&front.bytes);
    drop(front);

    let copied = write_new(&job.output, |out| {
        out.write_all(&head)?;
        let real: u64 = kept.iter().map(|b| b.end.min(movie.length) - b.start).sum();
        let all = head.len() as u64 + real;
        let mut done = head.len() as u64;
        let mut buffer = vec![0u8; block_size(job.memory_budget)];
        let mut input = input;
        for b in &kept {
            input.seek(SeekFrom::Start(b.start))?;
            let mut left = b.end.min(movie.length) - b.start;
            while left > 0 {
                let n = left.min(buffer.len() as u64) as usize;
                input.read_exact(&mut buffer[..n])?;
                out.write_all(&buffer[..n])?;
                left -= n as u64;
                done += n as u64;
                progress(done, all);
            }
        }
        Ok(())
    });
    copied.map_err(|e| EmbedError::Write {
        path: job.output.clone(),
        reason: e.to_string(),
    })?;
    Ok(report)
}

/// Adds tracks to a file this process has just written, moving its index
/// to the front. The media data is moved within the file, so no second
/// copy of it is ever on the disk. `default` counts the added tracks.
#[cfg(feature = "media")]
pub fn finish_in_place(
    path: &Path,
    container: EmbedContainer,
    tracks: &[EmbedTrack],
    default: Option<usize>,
    budget: Option<u64>,
) -> Result<EmbedReport, EmbedError> {
    let failed = |reason: String| EmbedError::Write {
        path: path.to_owned(),
        reason,
    };
    let mut file = File::options()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| failed(e.to_string()))?;
    let Layout::Movie(movie) = Layout::read(&file).map_err(|e| failed(e.to_string()))? else {
        return Err(failed("the file written has no index".to_owned()));
    };
    let additions = Additions {
        tracks,
        default,
        drop_source: false,
        flavor: movie.flavor,
    };
    let built = add_tracks(Node::parse(*b"moov", &movie.moov), &additions)?;
    let kept: Vec<Extent> = movie
        .boxes
        .iter()
        .filter(|b| &b.kind == b"mdat")
        .copied()
        .collect();
    let mut head = Vec::new();
    Node::made(*b"ftyp", brands(container, movie.ftyp.as_deref())).write(&mut head);
    let front = lay_out(
        built.moov,
        &built.text,
        built.added,
        head.len() as u64,
        kept.iter().map(|b| b.end - b.start).sum(),
        &|old| distance(&kept, old),
    )
    .ok_or_else(|| failed("the index written points outside the media data".to_owned()))?;
    head.extend_from_slice(&front.bytes);
    drop(front);

    let mut to: u64 = head.len() as u64 + kept.iter().map(|b| b.end - b.start).sum::<u64>();
    let end = to;
    let mut buffer = vec![0u8; block_size(budget)];
    let mut move_all = || -> io::Result<()> {
        // From the end backwards: every block lands past where it was, so
        // it only overwrites what has already moved.
        for b in kept.iter().rev() {
            let mut from = b.end;
            while from > b.start {
                let n = (from - b.start).min(buffer.len() as u64) as usize;
                from -= n as u64;
                to -= n as u64;
                if to < from {
                    return Err(io::Error::other("the media data would move backwards"));
                }
                file.seek(SeekFrom::Start(from))?;
                file.read_exact(&mut buffer[..n])?;
                file.seek(SeekFrom::Start(to))?;
                file.write_all(&buffer[..n])?;
            }
        }
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&head)?;
        file.set_len(end)
    };
    move_all().map_err(|e| failed(e.to_string()))?;
    Ok(built.report)
}

/// How far into the boxes copied after the index an old position lies.
fn distance(kept: &[Extent], old: u64) -> Option<u64> {
    let mut before = 0;
    for b in kept {
        if (b.start..b.end).contains(&old) {
            return Some(before + old - b.start);
        }
        before += b.end - b.start;
    }
    None
}

/// Creates `path` and fills it with `write`, removing it again when that
/// fails.
fn write_new(path: &Path, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    let mut out = File::create(path)?;
    let written = write(&mut out).and_then(|()| out.flush());
    if written.is_err() {
        drop(out);
        let _ = std::fs::remove_file(path);
    }
    written
}

/// Refuses a source with a stream the output's flavor does not carry.
fn check_carried(tracks: &[Track], flavor: Flavor) -> Result<(), EmbedError> {
    let media = |t: &&Track| matches!(&t.handler, b"vide" | b"soun");
    let Some((i, track)) = tracks
        .iter()
        .enumerate()
        .find(|(_, t)| media(t) && !bmff::carried_by(flavor, t.codec))
    else {
        return Ok(());
    };
    // The source came in the other flavor, so that one has them all.
    let (this, suggest) = match flavor {
        Flavor::Mp4 => (".mp4", ".mov"),
        Flavor::Mov => (".mov", ".mp4"),
    };
    Err(EmbedError::NotCarried {
        message: format!(
            "stream {i} ({}, {}) cannot go into {this}",
            kind_of(track),
            codec_name(track)
        ),
        suggest: Some(suggest),
    })
}

fn kind_of(track: &Track) -> &'static str {
    match &track.handler {
        b"vide" => "video",
        b"soun" => "audio",
        _ if track.is_subtitle() => "subtitle",
        _ => "data",
    }
}

/// A codec's usual name from its sample entry's code, or the code.
fn codec_name(track: &Track) -> String {
    match &track.codec {
        // Codes that say "MPEG-4" and leave the codec to the descriptor.
        b"mp4a" | b"mp4v" if matches!(track.object_type, 0x69 | 0x6b) => "mp3",
        b"mp4a" | b"mp4v" if matches!(track.object_type, 0x60..=0x65) => "mpeg2video",
        b"mp4a" | b"mp4v" if track.object_type == 0x6c => "mjpeg",
        b"avc1" | b"avc3" => "h264",
        b"hvc1" | b"hev1" | b"dvh1" | b"dvhe" => "hevc",
        b"av01" => "av1",
        b"vp09" => "vp9",
        b"apch" | b"apcn" | b"apcs" | b"apco" | b"ap4h" | b"ap4x" => "prores",
        b"mp4v" => "mpeg4",
        b"mp4a" => "aac",
        b"ac-3" => "ac3",
        b"ec-3" => "eac3",
        b"alac" => "alac",
        b"Opus" => "opus",
        b"fLaC" => "flac",
        b"sowt" | b"twos" | b"lpcm" | b"in24" | b"in32" | b"fl32" | b"fl64" | b"raw " | b"NONE" => {
            "pcm"
        }
        b"tx3g" => "mov_text",
        b"tmcd" => "timecode",
        code => return String::from_utf8_lossy(code).trim().to_owned(),
    }
    .to_owned()
}
