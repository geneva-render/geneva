//! Boxes: reading the index of an MP4 or QuickTime file, changing it and
//! writing it back. Everything not named here is carried as the bytes it
//! was, which is what keeps edit lists, colour tags, Dolby Vision
//! configuration, timecode and the rest as the source had them.

use std::borrow::Cow;

/// A four-character code.
pub type FourCc = [u8; 4];

/// One box of the index.
#[derive(Debug, Clone)]
pub struct Node<'a> {
    pub kind: FourCc,
    pub body: Body<'a>,
}

/// What a box holds.
#[derive(Debug, Clone)]
pub enum Body<'a> {
    /// Bytes, as they are written.
    Raw(Cow<'a, [u8]>),
    /// Boxes, and any bytes after the last one that make no box.
    Boxes(Vec<Node<'a>>, &'a [u8]),
}

/// The boxes that hold the ones this module reads or changes.
const CONTAINERS: [&FourCc; 7] = [
    b"trak", b"mdia", b"minf", b"stbl", b"edts", b"tref", b"dinf",
];

/// Reads a big-endian number of two, four or eight bytes at `at`.
pub fn number(bytes: &[u8], at: usize, len: usize) -> Option<u64> {
    let field = bytes.get(at..at.checked_add(len)?)?;
    Some(field.iter().fold(0, |n, b| (n << 8) | u64::from(*b)))
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    number(bytes, at, 4).unwrap_or(0) as u32
}

/// Splits `bytes` into boxes. The second half is what is left when the
/// rest makes no box, such as the four zero bytes that end some lists.
pub fn split(mut bytes: &[u8]) -> (Vec<(FourCc, &[u8])>, &[u8]) {
    let mut out = Vec::new();
    while bytes.len() >= 8 {
        let mut header = 8;
        let mut size = number(bytes, 0, 4).unwrap_or(0);
        if size == 1 {
            header = 16;
            size = number(bytes, 8, 8).unwrap_or(0);
        }
        if size < header || size > bytes.len() as u64 {
            break;
        }
        let kind = [bytes[4], bytes[5], bytes[6], bytes[7]];
        out.push((kind, &bytes[header as usize..size as usize]));
        bytes = &bytes[size as usize..];
    }
    (out, bytes)
}

impl<'a> Node<'a> {
    /// The box `kind` holding `body`, opened when it is one of the
    /// containers this module looks into.
    pub fn parse(kind: FourCc, body: &'a [u8]) -> Self {
        let body = if CONTAINERS.contains(&&kind) || &kind == b"moov" {
            let (boxes, tail) = split(body);
            Body::Boxes(
                boxes.into_iter().map(|(k, b)| Self::parse(k, b)).collect(),
                tail,
            )
        } else {
            Body::Raw(Cow::Borrowed(body))
        };
        Self { kind, body }
    }

    /// A box of bytes made here.
    pub fn made(kind: FourCc, body: Vec<u8>) -> Self {
        Self {
            kind,
            body: Body::Raw(Cow::Owned(body)),
        }
    }

    /// A box of boxes made here.
    pub fn group(kind: FourCc, boxes: Vec<Self>) -> Self {
        Self {
            kind,
            body: Body::Boxes(boxes, &[]),
        }
    }

    /// The boxes inside.
    pub fn boxes(&self) -> &[Self] {
        match &self.body {
            Body::Boxes(b, _) => b,
            Body::Raw(_) => &[],
        }
    }

    /// The boxes inside, to change.
    pub fn boxes_mut(&mut self) -> Option<&mut Vec<Self>> {
        match &mut self.body {
            Body::Boxes(b, _) => Some(b),
            Body::Raw(_) => None,
        }
    }

    /// The bytes inside, empty for a box of boxes.
    pub fn bytes(&self) -> &[u8] {
        match &self.body {
            Body::Raw(b) => b,
            Body::Boxes(..) => &[],
        }
    }

    /// The bytes inside, to change.
    pub fn bytes_mut(&mut self) -> &mut Vec<u8> {
        if matches!(self.body, Body::Boxes(..)) {
            self.body = Body::Raw(Cow::Owned(Vec::new()));
        }
        match &mut self.body {
            Body::Raw(b) => b.to_mut(),
            Body::Boxes(..) => unreachable!("replaced above"),
        }
    }

    /// The first box at a path of kinds below this one.
    pub fn find(&self, path: &[&FourCc]) -> Option<&Self> {
        path.iter().try_fold(self, |node, kind| {
            node.boxes().iter().find(|b| b.kind == **kind)
        })
    }

    /// The first box at a path of kinds below this one, to change.
    pub fn find_mut(&mut self, path: &[&FourCc]) -> Option<&mut Self> {
        path.iter().try_fold(self, |node, kind| {
            node.boxes_mut()?.iter_mut().find(|b| b.kind == **kind)
        })
    }

    /// The bytes of the box at `path`, empty when there is none.
    pub fn field(&self, path: &[&FourCc]) -> &[u8] {
        self.find(path).map_or(&[], Node::bytes)
    }

    /// The box's size once written, header included.
    pub fn size(&self) -> u64 {
        let body = match &self.body {
            Body::Raw(b) => b.len() as u64,
            Body::Boxes(b, tail) => b.iter().map(Node::size).sum::<u64>() + tail.len() as u64,
        };
        body + if body + 8 > u64::from(u32::MAX) {
            16
        } else {
            8
        }
    }

    /// Appends the box to `out`.
    pub fn write(&self, out: &mut Vec<u8>) {
        let size = self.size();
        match u32::try_from(size) {
            Ok(size) => {
                out.extend_from_slice(&size.to_be_bytes());
                out.extend_from_slice(&self.kind);
            }
            Err(_) => {
                out.extend_from_slice(&1u32.to_be_bytes());
                out.extend_from_slice(&self.kind);
                out.extend_from_slice(&size.to_be_bytes());
            }
        }
        match &self.body {
            Body::Raw(b) => out.extend_from_slice(b),
            Body::Boxes(b, tail) => {
                for node in b {
                    node.write(out);
                }
                out.extend_from_slice(tail);
            }
        }
    }
}

/// A header with a version: `mvhd`, `tkhd` and `mdhd` widen their times
/// from four bytes to eight in version 1.
pub struct Header<'a>(pub &'a [u8]);

impl Header<'_> {
    /// Bytes of one time field.
    pub fn wide(&self) -> usize {
        if self.0.first() == Some(&1) { 8 } else { 4 }
    }

    /// The timescale and duration of an `mvhd` or `mdhd`.
    pub fn time(&self) -> (u32, u64) {
        let w = self.wide();
        (
            u32_at(self.0, 4 + 2 * w),
            known(number(self.0, 8 + 2 * w, w), w),
        )
    }

    /// A `tkhd`'s track ID.
    pub fn track_id(&self) -> u32 {
        u32_at(self.0, 4 + 2 * self.wide())
    }

    /// Where a `tkhd`'s alternate group starts.
    pub fn group_at(&self) -> usize {
        4 + 3 * self.wide() + 8 + 8 + 2
    }
}

/// A duration field, with "all ones" read as unknown.
fn known(value: Option<u64>, width: usize) -> u64 {
    let unknown = if width == 8 {
        u64::MAX
    } else {
        u64::from(u32::MAX)
    };
    value.filter(|v| *v != unknown).unwrap_or(0)
}

/// Which of the two related formats a file is written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    /// MPEG-4, which `.mp4` and `.m4v` are.
    Mp4,
    /// QuickTime, which `.mov` is.
    Mov,
}

/// What the file needs to know of a track.
#[derive(Debug, Clone, Default)]
pub struct Track {
    pub id: u32,
    pub handler: FourCc,
    /// The sample entry's code, `avc1` for one.
    pub codec: FourCc,
    /// The MPEG-4 object type its `esds` gives, 0 without one.
    pub object_type: u8,
    pub enabled: bool,
    pub alternate_group: u16,
    /// The full language tag when the file has one, or the code.
    pub language: Option<String>,
    /// Whether another track points at this one as its chapter list.
    pub chapters: bool,
}

impl Track {
    /// Whether a player would list the track under subtitles.
    pub fn is_subtitle(&self) -> bool {
        !self.chapters
            && matches!(
                &self.handler,
                b"sbtl" | b"subt" | b"text" | b"subp" | b"clcp"
            )
    }
}

/// Reads the facts of every track of a `moov`, in order.
pub fn tracks(moov: &Node) -> Vec<Track> {
    let traks = || moov.boxes().iter().filter(|b| &b.kind == b"trak");
    let chapter_ids: Vec<u32> = traks()
        .flat_map(|t| t.field(&[b"tref", b"chap"]).chunks_exact(4))
        .map(|id| u32_at(id, 0))
        .collect();
    traks()
        .map(|t| {
            let tkhd = t.field(&[b"tkhd"]);
            let header = Header(tkhd);
            let id = header.track_id();
            let hdlr = t.field(&[b"mdia", b"hdlr"]);
            let stsd = t.field(&[b"mdia", b"minf", b"stbl", b"stsd"]);
            let four = |b: &[u8], at: usize| {
                b.get(at..at + 4)
                    .map_or([0; 4], |f| [f[0], f[1], f[2], f[3]])
            };
            Track {
                id,
                handler: four(hdlr, 8),
                codec: four(stsd, 12),
                object_type: object_type(stsd).unwrap_or(0),
                enabled: tkhd.get(3).is_some_and(|f| f & 1 != 0),
                alternate_group: number(tkhd, header.group_at(), 2).unwrap_or(0) as u16,
                language: language(t),
                chapters: chapter_ids.contains(&id),
            }
        })
        .collect()
}

/// The object type in the first `esds` box of a sample description: the
/// decoder descriptor, inside the elementary stream's.
fn object_type(stsd: &[u8]) -> Option<u8> {
    let at = stsd.windows(4).position(|w| w == b"esds")? + 8;
    let mut rest = stsd.get(at..)?;
    // A descriptor's size takes up to four bytes, all but the last marked.
    let open = |bytes: &mut &[u8], tag: u8| -> Option<()> {
        let (first, tail) = bytes.split_first()?;
        let size = tail.iter().take(4).position(|b| b & 0x80 == 0)? + 1;
        *bytes = tail.get(size..)?;
        (*first == tag).then_some(())
    };
    open(&mut rest, 3)?;
    let flags = *rest.get(2)?;
    let mut skip = 3;
    if flags & 0x80 != 0 {
        skip += 2;
    }
    if flags & 0x40 != 0 {
        skip += 1 + usize::from(*rest.get(skip)?);
    }
    if flags & 0x20 != 0 {
        skip += 2;
    }
    rest = rest.get(skip..)?;
    open(&mut rest, 4)?;
    rest.first().copied()
}

/// A track's language: the extended tag if it has one, or the three
/// letters packed in its media header.
fn language(trak: &Node) -> Option<String> {
    if let Some(tag) = trak.field(&[b"mdia", b"elng"]).get(4..) {
        let tag = String::from_utf8_lossy(tag);
        let tag = tag.trim_end_matches('\0');
        if !tag.is_empty() {
            return Some(tag.to_owned());
        }
    }
    let mdhd = trak.field(&[b"mdia", b"mdhd"]);
    let packed = number(mdhd, 8 + 3 * Header(mdhd).wide(), 2)? as u16;
    // Below this the field is a QuickTime language number, English being 0.
    if packed < 0x400 {
        return (packed == 0).then(|| "eng".to_owned());
    }
    let letters: String = [10, 5, 0]
        .iter()
        .map(|shift| char::from(((packed >> shift) & 31) as u8 + 0x60))
        .collect();
    (letters.bytes().all(|b| b.is_ascii_lowercase()) && letters != "und").then_some(letters)
}

/// When a track's first sample is shown, in seconds of the movie: after
/// the empty edits that hold it back, and later still by as much as the
/// first composition time lies past where the edit starts.
pub fn first_shown(moov: &Node, trak: &Node) -> f64 {
    let (movie_scale, _) = Header(moov.field(&[b"mvhd"])).time();
    let (scale, _) = Header(trak.field(&[b"mdia", b"mdhd"])).time();
    if movie_scale == 0 || scale == 0 {
        return 0.0;
    }
    let mut held = 0u64;
    let mut from = None;
    let elst = trak.field(&[b"edts", b"elst"]);
    let wide = Header(elst).wide();
    let count = u32_at(elst, 4) as usize;
    for entry in elst
        .get(8..)
        .unwrap_or(&[])
        .chunks_exact(2 * wide + 4)
        .take(count)
    {
        let media = number(entry, wide, wide).unwrap_or(0);
        let empty = if wide == 8 {
            media == u64::MAX
        } else {
            media == u64::from(u32::MAX)
        };
        if !empty {
            from = Some(media as i64);
            break;
        }
        held += number(entry, 0, wide).unwrap_or(0);
    }
    let first = first_composition_time(trak);
    let late = (first - from.unwrap_or(0)).max(0);
    held as f64 / f64::from(movie_scale) + late as f64 / f64::from(scale)
}

/// The earliest composition time of a track, in its own timescale. With
/// reordered frames it is not the first sample's, but it is within the
/// first few.
fn first_composition_time(trak: &Node) -> i64 {
    const LOOK: usize = 64;
    let stbl: &[&FourCc] = &[b"mdia", b"minf", b"stbl"];
    let runs = |kind: &FourCc| -> Vec<u32> {
        let mut path = stbl.to_vec();
        path.push(kind);
        let table = trak.field(&path);
        table
            .get(8..)
            .unwrap_or(&[])
            .chunks_exact(8)
            .flat_map(|r| std::iter::repeat_n(u32_at(r, 4), (u32_at(r, 0) as usize).min(LOOK)))
            .take(LOOK)
            .collect()
    };
    let offsets = runs(b"ctts");
    let mut decode = 0i64;
    let mut first = i64::MAX;
    for (i, step) in runs(b"stts").into_iter().enumerate() {
        // Signed in version 1, and written signed in version 0 as well.
        let offset = offsets.get(i).map_or(0, |o| i64::from(*o as i32));
        first = first.min(decode + offset);
        decode += i64::from(step);
    }
    if first == i64::MAX { 0 } else { first }
}

/// The frame a video track is shown in, turned as its matrix turns it:
/// width and height in pixels.
pub fn shown_size(trak: &Node) -> Option<(u32, u32)> {
    let tkhd = trak.field(&[b"tkhd"]);
    let matrix = Header(tkhd).group_at() + 6;
    let fixed = |at: usize| f64::from(u32_at(tkhd, at) as i32) / 65536.0;
    let [a, b, c, d] = [0, 4, 12, 16].map(|o| fixed(matrix + o));
    let size = |at: usize| f64::from(u32_at(tkhd, at)) / 65536.0;
    let (w, h) = (size(matrix + 36), size(matrix + 40));
    let turned = ((a * w).abs() + (c * h).abs(), (b * w).abs() + (d * h).abs());
    (turned.0 >= 1.0 && turned.1 >= 1.0).then(|| (turned.0.round() as u32, turned.1.round() as u32))
}

/// Whether a track's samples lie in another file.
pub fn is_external(trak: &Node) -> bool {
    let dref = trak.field(&[b"mdia", b"minf", b"dinf", b"dref"]);
    split(dref.get(8..).unwrap_or(&[]))
        .0
        .iter()
        .any(|(_, entry)| entry.get(3).is_some_and(|f| f & 1 == 0) && entry.len() > 5)
}

/// Points every chunk of a track at where `moved` says its bytes went.
/// The table is widened to 64-bit offsets first when `wide` asks for it.
/// `None` when a chunk lies outside what was copied.
pub fn move_chunks(trak: &mut Node, wide: bool, moved: &dyn Fn(u64) -> Option<u64>) -> Option<()> {
    let stbl = trak.find_mut(&[b"mdia", b"minf", b"stbl"])?;
    for table in stbl.boxes_mut()? {
        match &table.kind {
            b"stco" if wide => {
                let old = std::mem::take(table.bytes_mut());
                let mut new = old.get(..8)?.to_vec();
                for entry in old[8..].chunks_exact(4) {
                    new.extend_from_slice(&moved(u64::from(u32_at(entry, 0)))?.to_be_bytes());
                }
                *table = Node::made(*b"co64", new);
            }
            b"stco" => move_entries(table.bytes_mut(), 8, 4, moved)?,
            b"co64" => move_entries(table.bytes_mut(), 8, 8, moved)?,
            // Where the encryption data of protected samples lies.
            b"saio" => {
                let bytes = table.bytes_mut();
                let at = if bytes.get(3).is_some_and(|f| f & 1 != 0) {
                    16
                } else {
                    8
                };
                let width = Header(bytes).wide();
                move_entries(bytes, at, width, moved)?;
            }
            _ => {}
        }
    }
    Some(())
}

fn move_entries(
    bytes: &mut [u8],
    at: usize,
    width: usize,
    moved: &dyn Fn(u64) -> Option<u64>,
) -> Option<()> {
    for entry in bytes.get_mut(at..)?.chunks_exact_mut(width) {
        let to = moved(number(entry, 0, width)?)?;
        if width == 4 {
            entry.copy_from_slice(&u32::try_from(to).ok()?.to_be_bytes());
        } else {
            entry.copy_from_slice(&to.to_be_bytes());
        }
    }
    Some(())
}

/// Whether video or audio with this sample entry code may be put into a
/// file of the other format than the one it came in.
pub fn carried_by(flavor: Flavor, codec: FourCc) -> bool {
    match flavor {
        Flavor::Mp4 => matches!(
            &codec,
            b"avc1"
                | b"avc3"
                | b"hvc1"
                | b"hev1"
                | b"dvh1"
                | b"dvhe"
                | b"dva1"
                | b"dvav"
                | b"vvc1"
                | b"vvi1"
                | b"av01"
                | b"vp09"
                | b"mp4v"
                | b"mp4a"
                | b"ac-3"
                | b"ec-3"
                | b"alac"
                | b"Opus"
                | b"fLaC"
        ),
        // What was defined for MPEG-4 files only.
        Flavor::Mov => !matches!(
            &codec,
            b"Opus"
                | b"fLaC"
                | b"vp08"
                | b"vp09"
                | b"ac-4"
                | b"ipcm"
                | b"fpcm"
                | b"mha1"
                | b"mha2"
                | b"mhm1"
                | b"mhm2"
                | b"mlpa"
                | b"dtsc"
                | b"dtse"
                | b"dtsh"
                | b"dtsl"
                | b"dtsx"
                | b"encv"
                | b"enca"
        ),
    }
}

/// Rewrites what the two formats spell differently in a `moov`. The
/// media, its sample tables and its edit lists are the same in both.
pub fn convert(moov: &mut Node, to: Flavor) {
    let Some(boxes) = moov.boxes_mut() else {
        return;
    };
    for node in boxes {
        match &node.kind {
            b"meta" if to == Flavor::Mp4 => iso_meta(node),
            b"trak" => convert_track(node, to),
            _ => {}
        }
    }
}

fn convert_track(trak: &mut Node, to: Flavor) {
    if let (Some(meta), Flavor::Mp4) = (trak.find_mut(&[b"meta"]), to) {
        iso_meta(meta);
    }
    let handler = trak
        .field(&[b"mdia", b"hdlr"])
        .get(8..12)
        .map(<[u8]>::to_vec);
    if let Some(hdlr) = trak.find_mut(&[b"mdia", b"hdlr"]) {
        convert_handler(hdlr.bytes_mut(), to);
    }
    if let Some(minf) = trak.find_mut(&[b"mdia", b"minf"]).and_then(Node::boxes_mut) {
        // QuickTime names the handler of the data as well as the media's.
        minf.retain(|b| &b.kind != b"hdlr");
        if to == Flavor::Mov {
            let at = minf
                .iter()
                .position(|b| &b.kind == b"dinf")
                .unwrap_or(minf.len());
            minf.insert(at, handler_box(*b"dhlr", *b"url ", "DataHandler", to));
        }
    }
    if let Some(dref) = trak.find_mut(&[b"mdia", b"minf", b"dinf", b"dref"]) {
        let count = dref.bytes().get(4..8).map_or(1, |b| u32_at(b, 0));
        let mut own = vec![0, 0, 0, 0];
        own.extend_from_slice(&count.to_be_bytes());
        for _ in 0..count.min(64) {
            Node::made(*b"url ", vec![0, 0, 0, 1]).write(&mut own);
        }
        if count <= 64 {
            *dref.bytes_mut() = own;
        }
    }
    let Some(stsd) = trak.find_mut(&[b"mdia", b"minf", b"stbl", b"stsd"]) else {
        return;
    };
    let old = std::mem::take(stsd.bytes_mut());
    let mut new = old.get(..8).unwrap_or(&[]).to_vec();
    let (entries, tail) = split(old.get(8..).unwrap_or(&[]));
    for (kind, body) in entries {
        let body = match (handler.as_deref(), to) {
            (Some(b"soun"), Flavor::Mp4) => iso_audio_entry(body),
            (Some(b"soun"), Flavor::Mov) if &kind == b"mp4a" => quicktime_aac_entry(body),
            (Some(b"vide"), Flavor::Mp4) => iso_video_entry(body),
            _ => None,
        }
        .unwrap_or_else(|| body.to_vec());
        Node::made(kind, body).write(&mut new);
    }
    new.extend_from_slice(tail);
    *stsd.bytes_mut() = new;
}

/// A QuickTime `meta` box starts with its boxes; an MPEG-4 one has a
/// version first.
fn iso_meta(meta: &mut Node) {
    if meta.bytes().get(4..8) == Some(b"hdlr") {
        meta.bytes_mut().splice(0..0, [0; 4]);
    }
}

/// A handler's name counts its bytes in QuickTime and ends in a zero in
/// MPEG-4.
fn convert_handler(hdlr: &mut Vec<u8>, to: Flavor) {
    if hdlr.len() < 24 {
        return;
    }
    let raw = &hdlr[24..];
    let counted = raw
        .first()
        .and_then(|n| raw.get(1..1 + usize::from(*n)))
        .filter(|n| n.len() + 2 >= raw.len());
    let name = counted
        .unwrap_or_else(|| raw.split(|b| *b == 0).next().unwrap_or(&[]))
        .to_vec();
    hdlr.truncate(24);
    hdlr[4..8].copy_from_slice(if to == Flavor::Mov { b"mhlr" } else { &[0; 4] });
    push_name(hdlr, &name, to);
}

fn push_name(out: &mut Vec<u8>, name: &[u8], flavor: Flavor) {
    match flavor {
        Flavor::Mov => {
            // The count is one byte; a cut must not split a character.
            let mut end = name.len().min(255);
            while end < name.len() && end > 0 && name[end] & 0xc0 == 0x80 {
                end -= 1;
            }
            out.push(end as u8);
            out.extend_from_slice(&name[..end]);
        }
        Flavor::Mp4 => {
            out.extend(name.iter().filter(|b| **b != 0));
            out.push(0);
        }
    }
}

/// An `hdlr` box.
pub fn handler_box(
    component: FourCc,
    handler: FourCc,
    name: &str,
    flavor: Flavor,
) -> Node<'static> {
    let mut body = vec![0; 4];
    body.extend_from_slice(if flavor == Flavor::Mov {
        &component
    } else {
        &[0; 4]
    });
    body.extend_from_slice(&handler);
    body.extend_from_slice(&[0; 12]);
    push_name(&mut body, name.as_bytes(), flavor);
    Node::made(*b"hdlr", body)
}

/// The fixed part of a sound sample entry, before the boxes.
const SOUND_ENTRY: usize = 28;

/// A sound sample entry as MPEG-4 writes it, from QuickTime's: the later
/// versions' extra fields go, and the decoder's configuration comes out
/// of the `wave` box around it.
fn iso_audio_entry(body: &[u8]) -> Option<Vec<u8>> {
    let version = number(body, 8, 2)?;
    let mut fixed = body.get(..SOUND_ENTRY)?.to_vec();
    let boxes = match version {
        0 => &body[SOUND_ENTRY..],
        1 => body.get(SOUND_ENTRY + 16..)?,
        2 => {
            let rate = f64::from_bits(number(body, SOUND_ENTRY + 4, 8)?);
            let channels = number(body, SOUND_ENTRY + 12, 4)? as u16;
            fixed[16..18].copy_from_slice(&channels.to_be_bytes());
            fixed[18..20].copy_from_slice(&16u16.to_be_bytes());
            // 16.16, which a rate of 65536 Hz or more does not fit; the
            // decoder's configuration has the rate either way.
            let rate = if rate < 65536.0 { rate as u32 } else { 0 };
            fixed[24..28].copy_from_slice(&(rate << 16).to_be_bytes());
            body.get(SOUND_ENTRY + 36..)?
        }
        _ => return None,
    };
    // Version, revision, vendor; compression and packet size.
    fixed[8..16].fill(0);
    fixed[20..24].fill(0);
    for (kind, inner) in split(boxes).0 {
        if &kind == b"wave" {
            for (kind, inner) in split(inner).0 {
                // The format's name again, an empty copy of its entry, and
                // the terminator.
                if &kind != b"frma" && kind != [0; 4] && !(&kind == b"mp4a" && inner.len() <= 4) {
                    Node::made(kind, inner.to_vec()).write(&mut fixed);
                }
            }
        } else if kind != [0; 4] {
            Node::made(kind, inner.to_vec()).write(&mut fixed);
        }
    }
    Some(fixed)
}

/// An AAC sample entry as QuickTime writes it, from MPEG-4's: version 1,
/// with the decoder's configuration in a `wave` box.
fn quicktime_aac_entry(body: &[u8]) -> Option<Vec<u8>> {
    if number(body, 8, 2)? != 0 {
        return None;
    }
    let (boxes, _) = split(body.get(SOUND_ENTRY..)?);
    let (_, esds) = boxes.iter().find(|(kind, _)| kind == b"esds")?;
    let mut out = body[..SOUND_ENTRY].to_vec();
    out[8..10].copy_from_slice(&1u16.to_be_bytes());
    // Compression -2: the packets vary in size.
    out[20..22].copy_from_slice(&0xfffe_u16.to_be_bytes());
    for field in [1024u32, 0, 0, 2] {
        out.extend_from_slice(&field.to_be_bytes());
    }
    Node::group(
        *b"wave",
        vec![
            Node::made(*b"frma", b"mp4a".to_vec()),
            Node::made(*b"mp4a", vec![0; 4]),
            Node::made(*b"esds", esds.to_vec()),
            Node::made([0; 4], Vec::new()),
        ],
    )
    .write(&mut out);
    for (kind, inner) in boxes.iter().filter(|(kind, _)| kind != b"esds") {
        Node::made(*kind, inner.to_vec()).write(&mut out);
    }
    Some(out)
}

/// The fixed part of a picture sample entry, before the boxes.
const PICTURE_ENTRY: usize = 78;

/// A picture sample entry as MPEG-4 writes it: QuickTime's colour box has
/// no range flag, and its list of boxes may end in four zero bytes.
fn iso_video_entry(body: &[u8]) -> Option<Vec<u8>> {
    let mut out = body.get(..PICTURE_ENTRY)?.to_vec();
    for (kind, inner) in split(&body[PICTURE_ENTRY..]).0 {
        let mut inner = inner.to_vec();
        if &kind == b"colr" && inner.len() == 10 && inner.starts_with(b"nclc") {
            inner[..4].copy_from_slice(b"nclx");
            inner.push(0);
        }
        Node::made(kind, inner).write(&mut out);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_untouched_tree_writes_back_the_same_bytes() {
        let mut stbl = Vec::new();
        Node::made(*b"stco", vec![0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 1, 0]).write(&mut stbl);
        // Four zero bytes after the last box, as QuickTime ends some lists.
        stbl.extend_from_slice(&[0; 4]);
        let node = Node::parse(*b"stbl", &stbl);
        let mut out = Vec::new();
        node.write(&mut out);
        assert_eq!(out[8..], stbl);
        assert_eq!(node.size(), out.len() as u64);
    }

    #[test]
    fn handler_names_change_form_and_keep_their_text() {
        let mov = handler_box(*b"mhlr", *b"soun", "Commentaire é", Flavor::Mov);
        let mut bytes = mov.bytes().to_vec();
        convert_handler(&mut bytes, Flavor::Mp4);
        assert_eq!(&bytes[4..8], &[0; 4]);
        assert_eq!(&bytes[24..], "Commentaire é\0".as_bytes());
        convert_handler(&mut bytes, Flavor::Mov);
        assert_eq!(bytes, mov.bytes());
    }

    #[test]
    fn an_aac_entry_survives_the_trip_to_quicktime_and_back() {
        let mut entry = vec![0; SOUND_ENTRY];
        entry[7] = 1;
        entry[17] = 2;
        entry[19] = 16;
        entry[24..28].copy_from_slice(&(48_000u32 << 16).to_be_bytes());
        Node::made(*b"esds", vec![0, 0, 0, 0, 3, 1, 9]).write(&mut entry);
        Node::made(*b"btrt", vec![0; 12]).write(&mut entry);
        let mov = quicktime_aac_entry(&entry).unwrap();
        assert_eq!(number(&mov, 8, 2), Some(1));
        assert_eq!(iso_audio_entry(&mov).unwrap(), entry);
    }

    #[test]
    fn chunks_move_and_widen() {
        let table = vec![0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 1, 0];
        let trak = || {
            let stbl = Node::group(*b"stbl", vec![Node::made(*b"stco", table.clone())]);
            Node::group(
                *b"trak",
                vec![Node::group(
                    *b"mdia",
                    vec![Node::group(*b"minf", vec![stbl])],
                )],
            )
        };
        let far = |o: u64| Some(o + (1 << 33));
        let mut t = trak();
        assert!(move_chunks(&mut t, false, &far).is_none());
        let mut t = trak();
        move_chunks(&mut t, true, &far).unwrap();
        let co64 = t.field(&[b"mdia", b"minf", b"stbl", b"co64"]);
        assert_eq!(number(co64, 8, 8), Some((1 << 33) + 256));
        let mut t = trak();
        assert!(move_chunks(&mut t, false, &|_| None).is_none());
    }
}
