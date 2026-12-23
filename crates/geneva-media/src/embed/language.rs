//! Language tags: checking a BCP 47 tag and finding the ISO 639-2 code a
//! container's own language field takes.

use crate::subtitles::{iso639_from_three, iso639_row};

/// A checked BCP 47 language tag, in its usual casing (`pt-BR`,
/// `zh-Hant`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanguageTag(String);

/// Tags registered before RFC 4646 that its grammar does not cover.
const IRREGULAR: &[&str] = &[
    "en-GB-oed",
    "i-ami",
    "i-bnn",
    "i-default",
    "i-enochian",
    "i-hak",
    "i-klingon",
    "i-lux",
    "i-mingo",
    "i-navajo",
    "i-pwn",
    "i-tao",
    "i-tay",
    "i-tsu",
    "sgn-BE-FR",
    "sgn-BE-NL",
    "sgn-CH-DE",
];

/// Two-letter codes withdrawn from ISO 639-1 that files still carry.
const WITHDRAWN: &[(&str, &str)] = &[("in", "id"), ("iw", "he"), ("ji", "yi"), ("mo", "ro")];

impl LanguageTag {
    /// The tag for "not said".
    pub fn undetermined() -> Self {
        Self("und".to_owned())
    }

    /// Checks `text` against the grammar of BCP 47 (RFC 5646) and, for a
    /// two-letter language, against ISO 639-1. Longer subtags are checked
    /// for shape only: the registry is not carried.
    pub fn parse(text: &str) -> Result<Self, String> {
        if let Some(tag) = IRREGULAR.iter().find(|t| t.eq_ignore_ascii_case(text)) {
            return Ok(Self((*tag).to_owned()));
        }
        if text.contains('_') {
            return Err("subtags are joined by '-', not '_'".to_owned());
        }
        let parts: Vec<&str> = text.split('-').collect();
        if parts
            .iter()
            .any(|p| p.is_empty() || p.len() > 8 || !p.bytes().all(|b| b.is_ascii_alphanumeric()))
        {
            return Err("a subtag is one to eight ASCII letters or digits".to_owned());
        }
        let alpha = |p: &str| p.bytes().all(|b| b.is_ascii_alphabetic());
        let mut out: Vec<String> = Vec::new();
        let mut i = 0;
        if !parts[0].eq_ignore_ascii_case("x") {
            let language = parts[0].to_ascii_lowercase();
            if !alpha(&language) || language.len() < 2 {
                return Err(format!("{:?} is not a language code", parts[0]));
            }
            // The grammar leaves room for longer ones; none is registered.
            if language.len() > 3 {
                return Err(format!(
                    "{:?} is not a language code, which has two or three letters",
                    parts[0]
                ));
            }
            if language.len() == 2
                && iso639_row(&language).is_none()
                && !WITHDRAWN.iter().any(|(old, _)| *old == language)
            {
                return Err(format!("{language:?} is not an ISO 639-1 language code"));
            }
            // BCP 47 writes the shorter code where there are both.
            let language =
                iso639_from_three(&language).map_or(language, |(two, _, _)| (*two).to_owned());
            i = 1;
            // Up to three extended language subtags after a short code.
            while i < parts.len() && i <= 3 && parts[i].len() == 3 && alpha(parts[i]) {
                i += 1;
            }
            out.push(language);
            out.extend(parts[1..i].iter().map(|p| p.to_ascii_lowercase()));
            if let Some(script) = parts.get(i).filter(|p| p.len() == 4 && alpha(p)) {
                let mut s = script.to_ascii_lowercase();
                s[..1].make_ascii_uppercase();
                out.push(s);
                i += 1;
            }
            if let Some(region) = parts.get(i).filter(|p| {
                (p.len() == 2 && alpha(p))
                    || (p.len() == 3 && p.bytes().all(|b| b.is_ascii_digit()))
            }) {
                out.push(region.to_ascii_uppercase());
                i += 1;
            }
            let variants = out.len();
            while let Some(variant) = parts
                .get(i)
                .filter(|p| p.len() >= 5 || (p.len() == 4 && p.as_bytes()[0].is_ascii_digit()))
            {
                let variant = variant.to_ascii_lowercase();
                if out[variants..].contains(&variant) {
                    return Err(format!("the variant {variant:?} is given twice"));
                }
                out.push(variant);
                i += 1;
            }
            let mut singletons = Vec::new();
            while let Some(single) = parts
                .get(i)
                .filter(|p| p.len() == 1 && !p.eq_ignore_ascii_case("x"))
            {
                let single = single.to_ascii_lowercase();
                if singletons.contains(&single) {
                    return Err(format!("the extension {single:?} is given twice"));
                }
                out.push(single.clone());
                singletons.push(single);
                i += 1;
                let first = i;
                while parts.get(i).is_some_and(|p| p.len() >= 2) {
                    out.push(parts[i].to_ascii_lowercase());
                    i += 1;
                }
                if i == first {
                    return Err("an extension has nothing after its letter".to_owned());
                }
            }
        }
        if parts.get(i).is_some_and(|p| p.eq_ignore_ascii_case("x")) {
            if i + 1 == parts.len() {
                return Err("a private-use tag has nothing after its 'x'".to_owned());
            }
            out.extend(parts[i..].iter().map(|p| p.to_ascii_lowercase()));
            i = parts.len();
        }
        match parts.get(i) {
            Some(extra) => Err(format!("{extra:?} does not fit where it stands")),
            None => Ok(Self(out.join("-"))),
        }
    }

    /// The tag's text.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this is the tag for "not said".
    pub fn is_undetermined(&self) -> bool {
        self.0 == "und"
    }

    /// The ISO 639-2 code for the tag's language. MP4 and QuickTime take
    /// the terminological code (`deu`), Matroska the bibliographic one
    /// (`ger`). A language with no three-letter code gives `und`.
    pub fn iso639_2(&self, bibliographic: bool) -> String {
        let base = self.0.split('-').next().unwrap_or("und");
        let base = WITHDRAWN
            .iter()
            .find(|(old, _)| *old == base)
            .map_or(base, |(_, new)| *new);
        match iso639_row(base) {
            Some((_, b, t)) => (*if bibliographic { b } else { t }).to_owned(),
            None if base.len() == 3 => base.to_owned(),
            None => "und".to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_tags_are_put_in_their_usual_casing() {
        for (given, kept) in [
            ("EN", "en"),
            ("pt-br", "pt-BR"),
            ("ZH-hant-tw", "zh-Hant-TW"),
            ("es-419", "es-419"),
            ("sl-rozaj-biske", "sl-rozaj-biske"),
            ("de-CH-1901", "de-CH-1901"),
            ("zh-yue", "zh-yue"),
            ("en-u-ca-gregory", "en-u-ca-gregory"),
            ("x-crew", "x-crew"),
            ("I-Klingon", "i-klingon"),
            ("yue", "yue"),
            ("ger", "de"),
            ("fra-CA", "fr-CA"),
            ("und", "und"),
        ] {
            assert_eq!(LanguageTag::parse(given).unwrap().as_str(), kept, "{given}");
        }
    }

    #[test]
    fn malformed_tags_are_refused() {
        for bad in [
            "",
            "e",
            "english",
            "en_US",
            "en-",
            "-en",
            "xx",
            "en-US-US",
            "en-a",
            "x",
            "12",
            "it IT",
            "en-toolongsubtag",
            "de-1901-1901",
        ] {
            assert!(LanguageTag::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_container_code_follows_the_container() {
        let code = |t: &str, b| LanguageTag::parse(t).unwrap().iso639_2(b);
        assert_eq!(code("de-AT", false), "deu");
        assert_eq!(code("de-AT", true), "ger");
        assert_eq!(code("pt-BR", false), "por");
        assert_eq!(code("iw", false), "heb");
        assert_eq!(code("yue", false), "yue");
        assert_eq!(code("x-crew", false), "und");
    }
}
