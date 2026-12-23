//! The parts of Matroska the muxer leaves out: a track's BCP 47 language.
//!
//! The muxer writes `Language`, three letters, and has no way to write
//! `LanguageBCP47`. So a track is given a placeholder for its name, long
//! enough for both, and once the file is written the placeholder is
//! replaced by the language, the name and padding. No size changes, so
//! nothing else in the file has to.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::Path;

const SEGMENT: u32 = 0x1853_8067;
const TRACKS: u32 = 0x1654_AE6B;
const CLUSTER: u32 = 0x1F43_B675;
const TRACK_ENTRY: u32 = 0xAE;
const NAME: u32 = 0x536E;
const LANGUAGE: u32 = 0x22_B59C;
const LANGUAGE_BCP47: u32 = 0x22_B59D;
const CRC32: u32 = 0xBF;

/// The header an element starts with: its ID, its size (`None` when it
/// is not known) and the header's own length.
fn header(bytes: &[u8]) -> Option<(u32, Option<u64>, usize)> {
    let id_len = bytes.first()?.leading_zeros() as usize + 1;
    if id_len > 4 {
        return None;
    }
    let id = bytes
        .get(..id_len)?
        .iter()
        .fold(0, |n, b| (n << 8) | u32::from(*b));
    let first = *bytes.get(id_len)?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 {
        return None;
    }
    let size = bytes.get(id_len..id_len + len)?;
    let mask = (1u64 << (7 * len)) - 1;
    let value = size.iter().fold(0, |n, b| (n << 8) | u64::from(*b)) & mask;
    Some((id, (value != mask).then_some(value), id_len + len))
}

/// An element among its parent's bytes: its ID, the whole of it, and
/// what it holds.
struct Element {
    id: u32,
    whole: Range<usize>,
    body: Range<usize>,
}

fn elements(bytes: &[u8], within: Range<usize>) -> Vec<Element> {
    let mut out = Vec::new();
    let mut at = within.start;
    while at < within.end {
        let Some((id, Some(size), head)) = header(&bytes[at..within.end]) else {
            break;
        };
        let start = at + head;
        let end = start.saturating_add(size as usize);
        if end > within.end {
            break;
        }
        out.push(Element {
            id,
            whole: at..end,
            body: start..end,
        });
        at = end;
    }
    out
}

/// Finds the `Tracks` element, ahead of the first cluster: where its
/// contents start in the file, and the contents.
fn read_tracks(file: &mut File) -> io::Result<Option<(u64, Vec<u8>)>> {
    let length = file.metadata()?.len();
    let mut at = 0u64;
    while at < length {
        let mut head = [0u8; 12];
        file.seek(SeekFrom::Start(at))?;
        let got = (length - at).min(12) as usize;
        file.read_exact(&mut head[..got])?;
        let Some((id, size, len)) = header(&head[..got]) else {
            break;
        };
        let body = at + len as u64;
        match (id, size) {
            // Its children are next.
            (SEGMENT, _) => at = body,
            (TRACKS, Some(size)) if body + size <= length => {
                file.seek(SeekFrom::Start(body))?;
                let mut bytes = vec![0; size as usize];
                file.read_exact(&mut bytes)?;
                return Ok(Some((body, bytes)));
            }
            (CLUSTER, _) | (_, None) => break,
            (_, Some(size)) => at = body.saturating_add(size),
        }
    }
    Ok(None)
}

/// The language of every track of a file, in the order it lists them:
/// the full tag where there is one, or the code.
pub fn languages(path: &Path) -> io::Result<Vec<Option<String>>> {
    let Some((_, bytes)) = read_tracks(&mut File::open(path)?)? else {
        return Ok(Vec::new());
    };
    Ok(elements(&bytes, 0..bytes.len())
        .into_iter()
        .filter(|e| e.id == TRACK_ENTRY)
        .map(|entry| {
            let fields = elements(&bytes, entry.body);
            [LANGUAGE_BCP47, LANGUAGE].iter().find_map(|id| {
                let field = fields.iter().find(|f| f.id == *id)?;
                let text = String::from_utf8_lossy(&bytes[field.body.clone()]);
                let text = text.trim_end_matches('\0');
                (!text.is_empty() && text != "und").then(|| text.to_owned())
            })
        })
        .collect())
}

/// What a track is to be labelled with once the file is written.
pub struct Label {
    /// The language tag.
    pub language: String,
    /// The name, if it has one.
    pub name: Option<String>,
}

impl Label {
    /// The name to give the muxer for the `i`th labelled track.
    pub fn placeholder(&self, i: usize) -> String {
        let mark = mark(i);
        let room = mark.len().max(self.fields().len() + 8);
        format!("{mark:.<room$}")
    }

    /// The elements that take the placeholder's place.
    fn fields(&self) -> Vec<u8> {
        let mut out = element(LANGUAGE_BCP47, self.language.as_bytes());
        if let Some(name) = &self.name {
            out.extend(element(NAME, name.as_bytes()));
        }
        out
    }
}

fn mark(i: usize) -> String {
    format!("geneva:track:{i}:")
}

/// An element with its size in as few bytes as hold it.
fn element(id: u32, body: &[u8]) -> Vec<u8> {
    let id = id.to_be_bytes();
    let skip = id.iter().position(|b| *b != 0).unwrap_or(3);
    let mut out = id[skip..].to_vec();
    let size = body.len() as u64;
    // All ones means "unknown", so each length holds one value less.
    let len = (1..=8).find(|n| size < (1 << (7 * n)) - 1).unwrap_or(8);
    let coded = size | (1 << (7 * len));
    out.extend_from_slice(&coded.to_be_bytes()[8 - len..]);
    out.extend_from_slice(body);
    out
}

/// Padding of exactly `len` bytes, two at least.
fn void(len: usize) -> Vec<u8> {
    // Two bytes of header, or three where the size takes two.
    if len - 2 < 127 {
        element(0xEC, &vec![0; len - 2])
    } else {
        element(0xEC, &vec![0; len - 3])
    }
}

/// Puts the labels where their placeholders are.
pub fn write_labels(path: &Path, labels: &[Label]) -> io::Result<()> {
    if labels.is_empty() {
        return Ok(());
    }
    let missing = || io::Error::other("a track's label has no place in the file written");
    let mut file = File::options().read(true).write(true).open(path)?;
    let (at, mut bytes) = read_tracks(&mut file)?.ok_or_else(missing)?;
    for (i, label) in labels.iter().enumerate() {
        let mark = mark(i);
        let place = elements(&bytes, 0..bytes.len())
            .into_iter()
            .filter(|e| e.id == TRACK_ENTRY)
            .flat_map(|e| elements(&bytes, e.body))
            .find(|f| f.id == NAME && bytes[f.body.clone()].starts_with(mark.as_bytes()))
            .map(|f| f.whole)
            .ok_or_else(missing)?;
        let mut fields = label.fields();
        let left = place
            .len()
            .checked_sub(fields.len())
            .filter(|n| *n >= 2)
            .ok_or_else(missing)?;
        fields.extend(void(left));
        bytes[place].copy_from_slice(&fields);
    }
    // A checksum of everything after it leads the element.
    if let Some(crc) = elements(&bytes, 0..bytes.len())
        .into_iter()
        .next()
        .filter(|e| e.id == CRC32 && e.body.len() == 4)
    {
        let sum = crc32(&bytes[crc.whole.end..]);
        bytes[crc.body].copy_from_slice(&sum.to_le_bytes());
    }
    file.seek(SeekFrom::Start(at))?;
    file.write_all(&bytes)
}

/// The CRC-32 of zlib and Ethernet.
fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0, |crc, b| {
        (0..8).fold(crc ^ u32::from(*b), |c, _| {
            (c >> 1) ^ (0xEDB8_8320 & (c & 1).wrapping_neg())
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_label_replaces_its_placeholder_in_place() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        for name in [None, Some("Português".to_owned()), Some("n".repeat(200))] {
            let label = Label {
                language: "pt-BR".to_owned(),
                name: name.clone(),
            };
            let entry = element(
                TRACK_ENTRY,
                &[
                    element(NAME, label.placeholder(0).as_bytes()),
                    element(LANGUAGE, b"por"),
                ]
                .concat(),
            );
            let tracks = element(TRACKS, &[element(CRC32, &[0; 4]), entry].concat());
            let file = [element(0x1A45_DFA3, &[]), element(SEGMENT, &tracks)].concat();
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("t.mkv");
            std::fs::write(&path, &file).unwrap();
            write_labels(&path, &[label]).unwrap();
            let after = std::fs::read(&path).unwrap();
            assert_eq!(after.len(), file.len());
            assert_eq!(languages(&path).unwrap(), [Some("pt-BR".to_owned())]);
            let text = String::from_utf8_lossy(&after).into_owned();
            assert!(!text.contains("geneva:track"));
            assert!(name.is_none_or(|n| text.contains(&n)));
        }
    }
}
