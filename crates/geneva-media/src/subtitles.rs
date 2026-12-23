//! Subtitle files as containers store them: writing SubRip and WebVTT,
//! language codes, and the cue payloads a muxer wants.
//!
//! Reading them is [`geneva_timeline::captions`], which is where the
//! resolver needs it; this module re-exports what it produces so that
//! nothing here has to know the difference.

use std::fmt::Write as _;

use geneva_timeline::Ratio;
use geneva_timeline::captions;

use crate::MediaError;

pub use geneva_timeline::captions::{Cue, stamp};

/// A subtitle file format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubtitleFormat {
    /// SubRip.
    Srt,
    /// WebVTT.
    WebVtt,
}

impl SubtitleFormat {
    /// Picks the format from a file extension.
    pub fn from_extension(ext: &str) -> Option<Self> {
        match ext.to_ascii_lowercase().as_str() {
            "srt" => Some(Self::Srt),
            "vtt" => Some(Self::WebVtt),
            _ => None,
        }
    }
}

fn wrap(e: &captions::CaptionError) -> MediaError {
    MediaError::Codec {
        context: "subtitle file".to_owned(),
        reason: e.to_string(),
    }
}

/// Parses SubRip or WebVTT text, telling them apart by the `WEBVTT`
/// header. Cues come back in file order.
pub fn parse(text: &str) -> Result<Vec<Cue>, MediaError> {
    captions::parse(text).map_err(|e| wrap(&e))
}

/// Parses SubRip text.
pub fn parse_srt(text: &str) -> Result<Vec<Cue>, MediaError> {
    captions::parse_srt(text).map_err(|e| wrap(&e))
}

/// Parses WebVTT text.
pub fn parse_webvtt(text: &str) -> Result<Vec<Cue>, MediaError> {
    captions::parse_webvtt(text).map_err(|e| wrap(&e))
}

/// Writes cues as SubRip text.
pub fn write_srt(cues: &[Cue]) -> String {
    let mut out = String::new();
    for (i, cue) in cues.iter().enumerate() {
        let _ = writeln!(
            out,
            "{}\n{} --> {}\n{}\n",
            i + 1,
            stamp(cue.start, ','),
            stamp(cue.end, ','),
            cue.text
        );
    }
    out
}

/// Writes cues as WebVTT text.
pub fn write_webvtt(cues: &[Cue]) -> String {
    let mut out = String::from("WEBVTT\n\n");
    for cue in cues {
        let _ = writeln!(
            out,
            "{} --> {}\n{}\n",
            stamp(cue.start, '.'),
            stamp(cue.end, '.'),
            cue.text
        );
    }
    out
}

/// ISO 639-1 codes with their ISO 639-2 equivalents: the bibliographic
/// code, then the terminological one. They differ for twenty languages.
const ISO639_TABLE: &[(&str, &str, &str)] = &[
    ("aa", "aar", "aar"),
    ("ab", "abk", "abk"),
    ("ae", "ave", "ave"),
    ("af", "afr", "afr"),
    ("ak", "aka", "aka"),
    ("am", "amh", "amh"),
    ("an", "arg", "arg"),
    ("ar", "ara", "ara"),
    ("as", "asm", "asm"),
    ("av", "ava", "ava"),
    ("ay", "aym", "aym"),
    ("az", "aze", "aze"),
    ("ba", "bak", "bak"),
    ("be", "bel", "bel"),
    ("bg", "bul", "bul"),
    ("bi", "bis", "bis"),
    ("bm", "bam", "bam"),
    ("bn", "ben", "ben"),
    ("bo", "tib", "bod"),
    ("br", "bre", "bre"),
    ("bs", "bos", "bos"),
    ("ca", "cat", "cat"),
    ("ce", "che", "che"),
    ("ch", "cha", "cha"),
    ("co", "cos", "cos"),
    ("cr", "cre", "cre"),
    ("cs", "cze", "ces"),
    ("cu", "chu", "chu"),
    ("cv", "chv", "chv"),
    ("cy", "wel", "cym"),
    ("da", "dan", "dan"),
    ("de", "ger", "deu"),
    ("dv", "div", "div"),
    ("dz", "dzo", "dzo"),
    ("ee", "ewe", "ewe"),
    ("el", "gre", "ell"),
    ("en", "eng", "eng"),
    ("eo", "epo", "epo"),
    ("es", "spa", "spa"),
    ("et", "est", "est"),
    ("eu", "baq", "eus"),
    ("fa", "per", "fas"),
    ("ff", "ful", "ful"),
    ("fi", "fin", "fin"),
    ("fj", "fij", "fij"),
    ("fo", "fao", "fao"),
    ("fr", "fre", "fra"),
    ("fy", "fry", "fry"),
    ("ga", "gle", "gle"),
    ("gd", "gla", "gla"),
    ("gl", "glg", "glg"),
    ("gn", "grn", "grn"),
    ("gu", "guj", "guj"),
    ("gv", "glv", "glv"),
    ("ha", "hau", "hau"),
    ("he", "heb", "heb"),
    ("hi", "hin", "hin"),
    ("ho", "hmo", "hmo"),
    ("hr", "hrv", "hrv"),
    ("ht", "hat", "hat"),
    ("hu", "hun", "hun"),
    ("hy", "arm", "hye"),
    ("hz", "her", "her"),
    ("ia", "ina", "ina"),
    ("id", "ind", "ind"),
    ("ie", "ile", "ile"),
    ("ig", "ibo", "ibo"),
    ("ii", "iii", "iii"),
    ("ik", "ipk", "ipk"),
    ("io", "ido", "ido"),
    ("is", "ice", "isl"),
    ("it", "ita", "ita"),
    ("iu", "iku", "iku"),
    ("ja", "jpn", "jpn"),
    ("jv", "jav", "jav"),
    ("ka", "geo", "kat"),
    ("kg", "kon", "kon"),
    ("ki", "kik", "kik"),
    ("kj", "kua", "kua"),
    ("kk", "kaz", "kaz"),
    ("kl", "kal", "kal"),
    ("km", "khm", "khm"),
    ("kn", "kan", "kan"),
    ("ko", "kor", "kor"),
    ("kr", "kau", "kau"),
    ("ks", "kas", "kas"),
    ("ku", "kur", "kur"),
    ("kv", "kom", "kom"),
    ("kw", "cor", "cor"),
    ("ky", "kir", "kir"),
    ("la", "lat", "lat"),
    ("lb", "ltz", "ltz"),
    ("lg", "lug", "lug"),
    ("li", "lim", "lim"),
    ("ln", "lin", "lin"),
    ("lo", "lao", "lao"),
    ("lt", "lit", "lit"),
    ("lu", "lub", "lub"),
    ("lv", "lav", "lav"),
    ("mg", "mlg", "mlg"),
    ("mh", "mah", "mah"),
    ("mi", "mao", "mri"),
    ("mk", "mac", "mkd"),
    ("ml", "mal", "mal"),
    ("mn", "mon", "mon"),
    ("mr", "mar", "mar"),
    ("ms", "may", "msa"),
    ("mt", "mlt", "mlt"),
    ("my", "bur", "mya"),
    ("na", "nau", "nau"),
    ("nb", "nob", "nob"),
    ("nd", "nde", "nde"),
    ("ne", "nep", "nep"),
    ("ng", "ndo", "ndo"),
    ("nl", "dut", "nld"),
    ("nn", "nno", "nno"),
    ("no", "nor", "nor"),
    ("nr", "nbl", "nbl"),
    ("nv", "nav", "nav"),
    ("ny", "nya", "nya"),
    ("oc", "oci", "oci"),
    ("oj", "oji", "oji"),
    ("om", "orm", "orm"),
    ("or", "ori", "ori"),
    ("os", "oss", "oss"),
    ("pa", "pan", "pan"),
    ("pi", "pli", "pli"),
    ("pl", "pol", "pol"),
    ("ps", "pus", "pus"),
    ("pt", "por", "por"),
    ("qu", "que", "que"),
    ("rm", "roh", "roh"),
    ("rn", "run", "run"),
    ("ro", "rum", "ron"),
    ("ru", "rus", "rus"),
    ("rw", "kin", "kin"),
    ("sa", "san", "san"),
    ("sc", "srd", "srd"),
    ("sd", "snd", "snd"),
    ("se", "sme", "sme"),
    ("sg", "sag", "sag"),
    ("sh", "hbs", "hbs"),
    ("si", "sin", "sin"),
    ("sk", "slo", "slk"),
    ("sl", "slv", "slv"),
    ("sm", "smo", "smo"),
    ("sn", "sna", "sna"),
    ("so", "som", "som"),
    ("sq", "alb", "sqi"),
    ("sr", "srp", "srp"),
    ("ss", "ssw", "ssw"),
    ("st", "sot", "sot"),
    ("su", "sun", "sun"),
    ("sv", "swe", "swe"),
    ("sw", "swa", "swa"),
    ("ta", "tam", "tam"),
    ("te", "tel", "tel"),
    ("tg", "tgk", "tgk"),
    ("th", "tha", "tha"),
    ("ti", "tir", "tir"),
    ("tk", "tuk", "tuk"),
    ("tl", "tgl", "tgl"),
    ("tn", "tsn", "tsn"),
    ("to", "ton", "ton"),
    ("tr", "tur", "tur"),
    ("ts", "tso", "tso"),
    ("tt", "tat", "tat"),
    ("tw", "twi", "twi"),
    ("ty", "tah", "tah"),
    ("ug", "uig", "uig"),
    ("uk", "ukr", "ukr"),
    ("ur", "urd", "urd"),
    ("uz", "uzb", "uzb"),
    ("ve", "ven", "ven"),
    ("vi", "vie", "vie"),
    ("vo", "vol", "vol"),
    ("wa", "wln", "wln"),
    ("wo", "wol", "wol"),
    ("xh", "xho", "xho"),
    ("yi", "yid", "yid"),
    ("yo", "yor", "yor"),
    ("za", "zha", "zha"),
    ("zh", "chi", "zho"),
    ("zu", "zul", "zul"),
];

/// The table's row for a two-letter code.
pub(crate) fn iso639_row(two: &str) -> Option<&'static (&'static str, &'static str, &'static str)> {
    ISO639_TABLE.iter().find(|(code, _, _)| *code == two)
}

/// The table's row for either of a language's three-letter codes.
pub(crate) fn iso639_from_three(
    three: &str,
) -> Option<&'static (&'static str, &'static str, &'static str)> {
    ISO639_TABLE
        .iter()
        .find(|(_, b, t)| *b == three || *t == three)
}

/// The three-letter ISO 639-2 code containers store, from a two-letter
/// ISO 639-1 code or a BCP 47 tag such as `pt-BR`; codes that are already
/// three letters or unknown pass through unchanged.
pub fn iso639_2(code: &str) -> String {
    let base = code
        .split(['-', '_'])
        .next()
        .unwrap_or(code)
        .to_ascii_lowercase();
    match iso639_row(&base) {
        Some((_, three, _)) => (*three).to_owned(),
        None => base,
    }
}

/// Removes `<...>` markup, for containers whose text format has no tags.
pub fn strip_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_tag = false;
    for c in text.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out
}

/// Shifts every cue by `offset`, dropping what ends before zero and
/// clamping what starts before it.
pub fn shift(cues: &mut Vec<Cue>, offset: Ratio) {
    if offset == Ratio::ZERO {
        return;
    }
    cues.retain_mut(|c| {
        c.start = c.start + offset;
        c.end = c.end + offset;
        if c.end <= Ratio::ZERO {
            return false;
        }
        c.start = c.start.max(Ratio::ZERO);
        true
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srt_and_webvtt_parse_to_the_same_cues() {
        let srt = "1\n00:00:01,500 --> 00:00:03,000\nHello\nworld\n\n2\n00:01:00,000 --> 00:01:02,250\n<i>Bye</i>\n";
        let vtt = "WEBVTT - test\n\nNOTE a note\n\nintro\n00:01.500 --> 00:03.000 line:90%\nHello\nworld\n\n00:01:00.000 --> 00:01:02.250\n<i>Bye</i>\n";
        let a = parse(srt).unwrap();
        let b = parse(vtt).unwrap();
        // The same times and text either way. SubRip cannot say where a
        // cue sits and WebVTT can, so only the placement differs.
        assert!(
            a.iter()
                .zip(&b)
                .all(|(x, y)| x.start == y.start && x.end == y.end && x.text == y.text)
        );
        assert_eq!(b[0].place.line, Some(90));
        assert!(a[0].place.is_empty());
        assert_eq!(a.len(), 2);
        assert_eq!(a[0].start, Ratio::new(3, 2));
        assert_eq!(a[0].text, "Hello\nworld");
        assert_eq!(a[1].end, Ratio::new(62_250, 1000));
        assert_eq!(strip_tags(&a[1].text), "Bye");
    }

    #[test]
    fn writers_round_trip() {
        let cues = vec![Cue::plain(Ratio::new(3, 2), Ratio::from_int(3), "Hi")];
        assert_eq!(parse(&write_srt(&cues)).unwrap(), cues);
        assert_eq!(parse(&write_webvtt(&cues)).unwrap(), cues);
        assert!(write_webvtt(&cues).starts_with("WEBVTT"));
    }

    #[test]
    fn shifting_drops_and_clamps() {
        let mut cues = vec![
            Cue::plain(Ratio::ZERO, Ratio::from_int(1), "a"),
            Cue::plain(Ratio::from_int(2), Ratio::from_int(4), "b"),
        ];
        shift(&mut cues, Ratio::from_int(-3));
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].start, Ratio::ZERO);
        assert_eq!(cues[0].end, Ratio::from_int(1));
    }

    #[test]
    fn language_codes_become_three_letters() {
        assert_eq!(iso639_2("en"), "eng");
        assert_eq!(iso639_2("pt-BR"), "por");
        assert_eq!(iso639_2("eng"), "eng");
        assert_eq!(iso639_2("xx"), "xx");
    }

    #[test]
    fn bad_timing_is_an_error() {
        assert!(parse("1\n00:00:01 --> 00:00:03\nx\n").is_err());
        assert!(parse("1\n00:00:05,000 --> 00:00:03,000\nx\n").is_err());
    }
}
