//! The text of a subtitle track: a file's cues with their markup taken
//! out, and the samples a track that shows one text at a time needs.

use geneva_timeline::captions::{self, stamp};

/// A stretch of a cue's text drawn in another face. Positions count
/// Unicode code points, as 3GPP timed text does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    /// First character.
    pub start: usize,
    /// One past the last character.
    pub end: usize,
    /// The face's bits: [`BOLD`], [`ITALIC`], [`UNDERLINE`].
    pub face: u8,
}

/// Bold, as a 3GPP style record writes it.
pub const BOLD: u8 = 1;
/// Italic.
pub const ITALIC: u8 = 2;
/// Underlined.
pub const UNDERLINE: u8 = 4;

/// One cue of a track, times in milliseconds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextCue {
    /// When it appears.
    pub start: i64,
    /// When it clears.
    pub end: i64,
    /// The text without markup, lines separated by `\n`.
    pub text: String,
    /// Where the face changes, in order and not overlapping.
    pub spans: Vec<Span>,
}

/// What reading one subtitle file found.
#[derive(Debug, Clone, Default)]
pub struct FileText {
    /// The cues that will be written, sorted by start time.
    pub cues: Vec<TextCue>,
    /// Cues in the file, skipped ones included.
    pub read: usize,
    /// Cues with no text once the markup is out.
    pub empty: usize,
    /// Cues that end where they start or before.
    pub no_duration: usize,
    /// Cues whose position, colour, font or voice was dropped.
    pub markup_dropped: usize,
}

/// Reads the bytes of a SubRip or WebVTT file.
pub fn read_file(bytes: &[u8]) -> Result<FileText, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| {
        format!(
            "not UTF-8: the byte at offset {} is not valid",
            e.valid_up_to()
        )
    })?;
    let text = text.trim_start_matches('\u{feff}');
    let webvtt = text.trim_start().starts_with("WEBVTT");
    let cues = captions::parse_file_cues(text).map_err(|e| e.to_string())?;
    let mut out = FileText {
        read: cues.len(),
        ..FileText::default()
    };
    for item in cues {
        let cue = item.cue;
        let plain = strip_markup(&cue.text, webvtt);
        let (start, end) = (millis(cue.start), millis(cue.end));
        if plain.text.trim().is_empty() {
            out.empty += 1;
            continue;
        }
        if end <= start {
            out.no_duration += 1;
            continue;
        }
        if plain.dropped || item.settings {
            out.markup_dropped += 1;
        }
        if plain.text.len() > MAX_SAMPLE_TEXT {
            return Err(format!(
                "the cue at {} holds {} bytes of text; a cue may hold {MAX_SAMPLE_TEXT}",
                stamp(cue.start, '.'),
                plain.text.len()
            ));
        }
        out.cues.push(TextCue {
            start,
            end,
            text: plain.text,
            spans: plain.spans,
        });
    }
    out.cues.sort_by_key(|c| c.start);
    Ok(out)
}

/// The text of one block of a SubRip or WebVTT track, without its markup.
#[cfg(feature = "media")]
pub fn read_block(text: &str, webvtt: bool) -> (String, Vec<Span>) {
    let plain = strip_markup(&text.replace("\r\n", "\n"), webvtt);
    (plain.text, plain.spans)
}

/// The most text one sample's 16-bit length can count.
const MAX_SAMPLE_TEXT: usize = 65_535;

fn millis(t: geneva_timeline::Ratio) -> i64 {
    (t * geneva_timeline::Ratio::from_int(1000)).round()
}

/// A cue's text without its markup.
#[derive(Debug, Default, PartialEq)]
struct Plain {
    text: String,
    spans: Vec<Span>,
    /// Whether something other than bold, italic and underline went.
    dropped: bool,
}

/// Takes the markup out of a cue: the tags SubRip files use, `{\...}`
/// overrides, and every WebVTT tag. A `<` that starts no tag stays.
fn strip_markup(text: &str, webvtt: bool) -> Plain {
    let mut out = Plain::default();
    let mut count = 0usize;
    // How many tags of each face are open, and the span being built.
    let mut open = [0u32; 3];
    let mut current: Option<Span> = None;
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        let mut taken = c.len_utf8();
        let mut push = Some(c);
        if c == '<' {
            if let Some((len, tag)) = tag_at(rest, webvtt) {
                taken = len;
                push = None;
                match tag {
                    Tag::Face(bit, on) => {
                        let n = &mut open[bit];
                        *n = if on { *n + 1 } else { n.saturating_sub(1) };
                    }
                    Tag::Break => push = Some('\n'),
                    Tag::Dropped => out.dropped = true,
                    Tag::Silent => {}
                }
            }
        } else if c == '{' && rest[1..].starts_with('\\') {
            if let Some(end) = rest.find('}') {
                taken = end + 1;
                push = None;
                for code in rest[2..end].split('\\') {
                    let (bit, value) = match code.split_at_checked(1) {
                        Some(("b", v)) => (0, v),
                        Some(("i", v)) => (1, v),
                        Some(("u", v)) => (2, v),
                        _ => (3, ""),
                    };
                    match value {
                        "0" if bit < 3 => open[bit] = 0,
                        "1" if bit < 3 => open[bit] = 1,
                        _ => out.dropped = true,
                    }
                }
            }
        } else if c == '&' && webvtt {
            if let Some((len, ch)) = entity_at(rest) {
                taken = len;
                push = Some(ch);
            }
        }
        rest = &rest[taken..];
        let Some(c) = push else { continue };
        let face = (0..3)
            .filter(|b| open[*b] > 0)
            .fold(0u8, |f, b| f | (1 << b));
        if current.is_some_and(|s| s.face != face) {
            out.spans.extend(current.take());
        }
        if face != 0 {
            current
                .get_or_insert(Span {
                    start: count,
                    end: count,
                    face,
                })
                .end = count + 1;
        }
        out.text.push(c);
        count += 1;
    }
    out.spans.extend(current);
    out
}

enum Tag {
    /// Opens or closes a face: 0 bold, 1 italic, 2 underline.
    Face(usize, bool),
    /// A line break.
    Break,
    /// Carried something that is lost.
    Dropped,
    /// Carried nothing a reader would miss.
    Silent,
}

/// The tag `text` starts with, if it does, and its length in bytes.
fn tag_at(text: &str, webvtt: bool) -> Option<(usize, Tag)> {
    let end = text.find('>')?;
    let body = &text[1..end];
    if body.contains('<') {
        return None;
    }
    let (closing, name) = match body.strip_prefix('/') {
        Some(rest) => (true, rest),
        None => (false, body),
    };
    let name: String = name
        .chars()
        .take_while(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_lowercase();
    // In "<i.loud>" the class is lost, the face is not.
    let tag = match name.as_str() {
        "b" => Tag::Face(0, !closing),
        "i" => Tag::Face(1, !closing),
        "u" => Tag::Face(2, !closing),
        "br" => Tag::Break,
        "font" | "s" | "span" | "c" | "v" if !closing => Tag::Dropped,
        "font" | "s" | "span" | "c" | "v" => Tag::Silent,
        // WebVTT has no text that looks like a tag: "<" is written "&lt;".
        _ if webvtt => Tag::Silent,
        _ => return None,
    };
    Some((end + 1, tag))
}

/// The WebVTT character reference `text` starts with, if it does.
fn entity_at(text: &str) -> Option<(usize, char)> {
    [
        ("&amp;", '&'),
        ("&lt;", '<'),
        ("&gt;", '>'),
        ("&nbsp;", '\u{a0}'),
        ("&lrm;", '\u{200e}'),
        ("&rlm;", '\u{200f}'),
    ]
    .into_iter()
    .find(|(name, _)| text.starts_with(name))
    .map(|(name, c)| (name.len(), c))
}

/// One sample of a track that shows a single text at a time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sample {
    /// How long it lasts, in milliseconds.
    pub duration: i64,
    /// Its bytes: a 3GPP timed text sample, two zero bytes for a gap.
    pub data: Vec<u8>,
}

/// The samples of a timed text track.
#[derive(Debug, Clone, Default)]
pub struct Flattened {
    /// The samples, covering the time from 0 with no holes.
    pub samples: Vec<Sample>,
    /// Cues that share some of their time with another.
    pub overlapping: usize,
}

/// Lays cues, sorted by start, end to end as timed text samples: `shift`
/// milliseconds after the track's zero, with an empty sample in every gap
/// and up to `until`. Where cues overlap, a sample holds every cue active
/// then, in start order, one under the other.
pub fn flatten(cues: &[TextCue], shift: i64, until: i64) -> Result<Flattened, String> {
    // A cue that starts before the track does is cut at its zero.
    let at = |t: i64| (t + shift).max(0);
    let mut cuts: Vec<i64> = cues.iter().flat_map(|c| [at(c.start), at(c.end)]).collect();
    cuts.push(0);
    // The gap after the last cue; a cue running past the end is not cut.
    let last = cuts.iter().copied().max().unwrap_or(0);
    cuts.push(until.max(last));
    cuts.sort_unstable();
    cuts.dedup();
    let mut out = Flattened::default();
    let mut overlapping = vec![false; cues.len()];
    let mut active: Vec<usize> = Vec::new();
    let mut next = 0;
    for pair in cuts.windows(2) {
        let (from, to) = (pair[0], pair[1]);
        active.retain(|i| at(cues[*i].end) > from);
        while next < cues.len() && at(cues[next].start) <= from {
            if at(cues[next].end) > from {
                active.push(next);
            }
            next += 1;
        }
        if active.len() > 1 {
            for i in &active {
                overlapping[*i] = true;
            }
        }
        let shown: Vec<&TextCue> = active.iter().map(|i| &cues[*i]).collect();
        let data = timed_text(&shown).ok_or_else(|| {
            format!(
                "the {} cues shown together at {} ms hold more than {MAX_SAMPLE_TEXT} bytes of text",
                shown.len(),
                from - shift
            )
        })?;
        match out.samples.last_mut() {
            // A gap cut by a cue that fell outside the track.
            Some(last) if last.data.len() == 2 && data.len() == 2 => last.duration += to - from,
            _ => out.samples.push(Sample {
                duration: to - from,
                data,
            }),
        }
    }
    out.overlapping = overlapping.iter().filter(|o| **o).count();
    Ok(out)
}

/// The size a style record gives its text, set from the frame's height
/// when the sample is written.
const STYLE_RECORD: usize = 12;

/// A 3GPP timed text sample showing `cues`: the text's length, the text,
/// and a `styl` box when a face changes. `None` when it does not fit.
fn timed_text(cues: &[&TextCue]) -> Option<Vec<u8>> {
    let mut text = String::new();
    let mut spans: Vec<Span> = Vec::new();
    let mut count = 0;
    for cue in cues {
        if !text.is_empty() {
            text.push('\n');
            count += 1;
        }
        text.push_str(&cue.text);
        spans.extend(cue.spans.iter().map(|s| Span {
            start: s.start + count,
            end: s.end + count,
            face: s.face,
        }));
        count += cue.text.chars().count();
    }
    let mut out = u16::try_from(text.len()).ok()?.to_be_bytes().to_vec();
    out.extend_from_slice(text.as_bytes());
    if !spans.is_empty() {
        let size = 10 + spans.len() * STYLE_RECORD;
        out.extend_from_slice(&(size as u32).to_be_bytes());
        out.extend_from_slice(b"styl");
        out.extend_from_slice(&u16::try_from(spans.len()).ok()?.to_be_bytes());
        for s in spans {
            out.extend_from_slice(&(s.start as u16).to_be_bytes());
            out.extend_from_slice(&(s.end as u16).to_be_bytes());
            out.extend_from_slice(&1u16.to_be_bytes());
            out.push(s.face);
            // The font size, filled in by `set_font_size`.
            out.push(0);
            out.extend_from_slice(&[255; 4]);
        }
    }
    Some(out)
}

/// Gives a sample's style records the size the track's text has: a record
/// restates the whole style, so it cannot leave the size to the default.
pub fn set_font_size(sample: &mut [u8], size: u8) {
    let text = 2 + usize::from(u16::from_be_bytes([sample[0], sample[1]]));
    let mut at = text + 10;
    while at + STYLE_RECORD <= sample.len() {
        sample[at + 7] = size;
        at += STYLE_RECORD;
    }
}

/// Reads a timed text sample back as a cue; `None` for a gap.
#[cfg_attr(not(feature = "media"), allow(dead_code))]
pub fn read_timed_text(data: &[u8], start: i64, end: i64) -> Option<TextCue> {
    let length = usize::from(u16::from_be_bytes([*data.first()?, *data.get(1)?]));
    let body = data.get(2..)?;
    let raw = &body[..length.min(body.len())];
    // QuickTime writes UTF-16 with a byte order mark when it has to.
    let text = match raw {
        [0xfe, 0xff, rest @ ..] => {
            let units: Vec<u16> = rest
                .chunks_exact(2)
                .map(|u| u16::from_be_bytes([u[0], u[1]]))
                .collect();
            String::from_utf16_lossy(&units)
        }
        _ => String::from_utf8_lossy(raw).into_owned(),
    };
    if text.trim().is_empty() {
        return None;
    }
    let mut spans = Vec::new();
    let mut boxes = body.get(length..).unwrap_or(&[]);
    while let Some(head) = boxes.get(..8) {
        let size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
        if size < 8 || size > boxes.len() {
            break;
        }
        if &head[4..] == b"styl" {
            for r in boxes
                .get(10..size)
                .unwrap_or(&[])
                .chunks_exact(STYLE_RECORD)
            {
                let span = Span {
                    start: usize::from(u16::from_be_bytes([r[0], r[1]])),
                    end: usize::from(u16::from_be_bytes([r[2], r[3]])),
                    face: r[6] & 7,
                };
                if span.face != 0 && span.end > span.start {
                    spans.push(span);
                }
            }
        }
        boxes = &boxes[size..];
    }
    Some(TextCue {
        start,
        end,
        text,
        spans,
    })
}

/// A cue as the text SubRip and Matroska hold, with `<b>`, `<i>` and
/// `<u>` around the stretches that have a face.
#[cfg_attr(not(feature = "media"), allow(dead_code))]
pub fn subrip_text(cue: &TextCue) -> String {
    const TAGS: [(u8, char); 3] = [(BOLD, 'b'), (ITALIC, 'i'), (UNDERLINE, 'u')];
    if cue.spans.is_empty() {
        return cue.text.clone();
    }
    let mut out = String::with_capacity(cue.text.len() + 14 * cue.spans.len());
    let mut chars = cue.text.chars();
    let mut at = 0;
    for span in &cue.spans {
        out.extend(chars.by_ref().take(span.start.saturating_sub(at)));
        let faces = TAGS.iter().filter(|(bit, _)| span.face & bit != 0);
        for (_, name) in faces.clone() {
            out.extend(['<', *name, '>']);
        }
        out.extend(chars.by_ref().take(span.end - span.start.max(at)));
        for (_, name) in faces.rev() {
            out.extend(['<', '/', *name, '>']);
        }
        at = span.end;
    }
    out.extend(chars);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cue(start: i64, end: i64, text: &str) -> TextCue {
        TextCue {
            start,
            end,
            text: text.to_owned(),
            spans: Vec::new(),
        }
    }

    /// Each sample as (duration, text).
    fn texts(f: &Flattened) -> Vec<(i64, String)> {
        f.samples
            .iter()
            .map(|s| {
                let n = usize::from(u16::from_be_bytes([s.data[0], s.data[1]]));
                (
                    s.duration,
                    String::from_utf8(s.data[2..2 + n].to_vec()).unwrap(),
                )
            })
            .collect()
    }

    #[test]
    fn overlapping_cues_share_a_sample_and_lose_nothing() {
        let cues = [cue(1000, 4000, "a"), cue(2000, 3000, "b")];
        let f = flatten(&cues, 0, 5000).unwrap();
        let want = [
            (1000, ""),
            (1000, "a"),
            (1000, "a\nb"),
            (1000, "a"),
            (1000, ""),
        ];
        assert_eq!(texts(&f), want.map(|(d, t)| (d, t.to_owned())));
        assert_eq!(f.overlapping, 2);
    }

    #[test]
    fn touching_cues_do_not_overlap_and_the_shift_moves_both_ends() {
        let cues = [cue(0, 1000, "a"), cue(1000, 2000, "b")];
        let f = flatten(&cues, 40, 1500).unwrap();
        let want = [(40, ""), (1000, "a"), (1000, "b")];
        assert_eq!(texts(&f), want.map(|(d, t)| (d, t.to_owned())));
        assert_eq!(f.overlapping, 0);
        // Before the track's zero nothing can be shown.
        let f = flatten(&cues, -1500, 700).unwrap();
        assert_eq!(texts(&f), [(500, "b".to_owned()), (200, String::new())]);
        // No cues at all is one gap.
        assert_eq!(flatten(&[], 0, 700).unwrap().samples.len(), 1);
    }

    #[test]
    fn markup_goes_and_faces_stay() {
        let p = strip_markup("{\\an8}<i>He <b>said</b></i> a < b, 3 <3", false);
        assert_eq!(p.text, "He said a < b, 3 <3");
        assert!(p.dropped);
        let span = |start, end, face| Span { start, end, face };
        assert_eq!(p.spans, [span(0, 3, ITALIC), span(3, 7, BOLD | ITALIC)]);
        let p = strip_markup("<font color=\"#fff\">x</font> <noise>", false);
        assert_eq!((p.text.as_str(), p.dropped), ("x <noise>", true));
        let p = strip_markup("<v Ann>Q&amp;A <00:01.000><c.red>&lt;ok&gt;</c>", true);
        assert_eq!((p.text.as_str(), p.dropped), ("Q&A <ok>", true));
        let p = strip_markup("{\\i1}עברית 😀{\\i0} fin", false);
        assert_eq!((p.text.as_str(), p.dropped), ("עברית 😀 fin", false));
        assert_eq!(p.spans, [span(0, 7, ITALIC)]);
    }

    #[test]
    fn a_file_is_sorted_and_its_unusable_cues_are_counted() {
        let srt = "\u{feff}2\r\n00:00:05,000 --> 00:00:06,000\r\nlater\r\n\r\n\
                   1\r\n00:00:01,250 --> 00:00:02,500\r\nfirst\r\nline\r\n\r\n\
                   3\r\n00:00:07,000 --> 00:00:08,000\r\n<i></i>\r\n\r\n\
                   4\r\n00:00:09,000 --> 00:00:08,000\r\nbackwards\r\n";
        let f = read_file(srt.as_bytes()).unwrap();
        assert_eq!((f.read, f.empty, f.no_duration), (4, 1, 1));
        assert_eq!(
            f.cues,
            [cue(1250, 2500, "first\nline"), cue(5000, 6000, "later")]
        );
        let vtt = "WEBVTT\n\n00:01.000 --> 00:02.000 line:0\n<v Bo>hi\n";
        let f = read_file(vtt.as_bytes()).unwrap();
        assert_eq!((f.markup_dropped, f.cues[0].text.as_str()), (1, "hi"));
    }

    #[test]
    fn a_file_in_another_encoding_names_the_byte() {
        let e = read_file(b"1\n00:00:01,000 --> 00:00:02,000\ncaf\xe9\n").unwrap_err();
        assert!(e.contains("offset 35"), "{e}");
    }

    #[test]
    fn samples_read_back_with_their_faces() {
        let mut c = cue(0, 1000, "un 😀 deux");
        c.spans = vec![Span {
            start: 3,
            end: 9,
            face: ITALIC,
        }];
        let mut f = flatten(std::slice::from_ref(&c), 0, 1000).unwrap();
        set_font_size(&mut f.samples[0].data, 54);
        let n = f.samples[0].data.len();
        assert_eq!(f.samples[0].data[n - 5], 54);
        assert_eq!(
            read_timed_text(&f.samples[0].data, 0, 1000),
            Some(c.clone())
        );
        assert_eq!(subrip_text(&c), "un <i>😀 deux</i>");
        assert_eq!(read_timed_text(&[0, 0], 0, 1), None);
    }
}
