//! Whole files: a source goes in, and what comes out is compared with it.

use std::path::{Path, PathBuf};

use super::bmff::{Node, split, tracks};
use super::*;

fn clip() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/media/clip.mp4")
}

fn track(language: &str, cues: &[(i64, i64, &str)]) -> EmbedTrack {
    EmbedTrack {
        language: LanguageTag::parse(language).unwrap(),
        name: None,
        hearing_impaired: false,
        forced: false,
        cues: cues
            .iter()
            .map(|&(start, end, text)| TextCue {
                start,
                end,
                text: text.to_owned(),
                spans: Vec::new(),
            })
            .collect(),
    }
}

fn job(input: &Path, output: &Path) -> EmbedJob {
    EmbedJob {
        input: input.to_owned(),
        output: output.to_owned(),
        container: EmbedContainer::from_path(output).unwrap(),
        tracks: vec![
            track("en", &[(200, 900, "Hello"), (1000, 1800, "Two\nlines")]),
            track("pt-BR", &[(200, 900, "Olá")]),
            track("he", &[(0, 500, "שלום"), (1500, 5000, "סוף")]),
        ],
        default: DefaultTrack::Language(LanguageTag::parse("pt-BR").unwrap()),
        drop_source_subtitles: false,
        memory_budget: None,
    }
}

/// The boxes of a file by name, in order.
fn top_level(bytes: &[u8]) -> Vec<(String, &[u8])> {
    let (boxes, tail) = split(bytes);
    assert!(tail.is_empty(), "the file is whole boxes");
    boxes
        .into_iter()
        .map(|(k, b)| (String::from_utf8_lossy(&k).into_owned(), b))
        .collect()
}

#[test]
fn the_index_comes_first_and_the_media_data_is_the_sources() {
    let dir = tempfile::tempdir().unwrap();
    let source = std::fs::read(clip()).unwrap();
    let media = top_level(&source)
        .into_iter()
        .find(|(k, _)| k == "mdat")
        .unwrap()
        .1;
    for name in ["out.mp4", "out.m4v", "out.mov"] {
        let out = dir.path().join(name);
        let report = embed(&job(&clip(), &out), &|_, _| {}).unwrap();
        assert_eq!(report.streams.len(), 2, "{name}");
        assert_eq!(report.tracks.len(), 3, "{name}");
        let bytes = std::fs::read(&out).unwrap();
        let boxes = top_level(&bytes);
        let order: Vec<&str> = boxes.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(order[..2], ["ftyp", "moov"], "{name}");
        assert!(
            boxes.iter().any(|(k, b)| k == "mdat" && *b == media),
            "{name}: the media data is copied as it lies"
        );
    }
}

#[test]
fn every_track_is_marked_for_a_players_menu() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.mp4");
    embed(&job(&clip(), &out), &|_, _| {}).unwrap();
    let bytes = std::fs::read(&out).unwrap();
    let moov = top_level(&bytes)
        .into_iter()
        .find(|(k, _)| k == "moov")
        .unwrap()
        .1;
    let moov = Node::parse(*b"moov", moov);
    let all = tracks(&moov);
    let added: Vec<_> = all.iter().filter(|t| t.is_subtitle()).collect();
    assert_eq!(added.len(), 3);
    assert_eq!(
        added.iter().map(|t| t.enabled).collect::<Vec<_>>(),
        [false, true, false],
        "only the default is on"
    );
    let group = added[0].alternate_group;
    assert_ne!(group, 0);
    assert!(added.iter().all(|t| t.alternate_group == group));
    assert!(
        all.iter()
            .all(|t| t.is_subtitle() || t.alternate_group != group),
        "subtitles share a group with nothing else"
    );
}

#[test]
fn a_source_track_kept_loses_its_place_as_the_default() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first.mp4");
    embed(&job(&clip(), &first), &|_, _| {}).unwrap();

    let kept = dir.path().join("kept.mp4");
    let mut again = job(&first, &kept);
    again.tracks = vec![track("fr", &[(0, 500, "Oui")])];
    again.default = DefaultTrack::None;
    let report = embed(&again, &|_, _| {}).unwrap();
    assert_eq!(report.streams.len(), 5);
    assert_eq!(report.tracks[0].index, 5, "new tracks come after");

    let bytes = std::fs::read(&kept).unwrap();
    let boxes = top_level(&bytes);
    let moov = boxes.iter().find(|(k, _)| k == "moov").unwrap().1;
    let on = tracks(&Node::parse(*b"moov", moov))
        .iter()
        .filter(|t| t.is_subtitle() && t.enabled)
        .count();
    assert_eq!(on, 0, "none is the default");

    let dropped = dir.path().join("dropped.mp4");
    again.output.clone_from(&dropped);
    again.drop_source_subtitles = true;
    let report = embed(&again, &|_, _| {}).unwrap();
    assert_eq!(report.streams.len(), 2);
    assert_eq!(report.tracks[0].index, 2);
}

#[test]
fn a_refused_job_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let copy = dir.path().join("clip.mp4");
    std::fs::copy(clip(), &copy).unwrap();
    let before = std::fs::read(&copy).unwrap();
    assert!(matches!(
        embed(&job(&copy, &copy), &|_, _| {}),
        Err(EmbedError::Write { .. })
    ));
    assert_eq!(std::fs::read(&copy).unwrap(), before);

    let missing = dir.path().join("missing.mp4");
    let out = dir.path().join("out.mp4");
    assert!(matches!(
        embed(&job(&missing, &out), &|_, _| {}),
        Err(EmbedError::Source { .. })
    ));
    let mut tight = job(&clip(), &out);
    tight.memory_budget = Some(1024);
    assert!(matches!(
        embed(&tight, &|_, _| {}),
        Err(EmbedError::Source { .. })
    ));
    assert!(!out.exists());
}

#[cfg(feature = "media")]
mod with_libraries {
    use super::*;
    use crate::codecs::read_packets;

    /// Every packet of the picture and the sound: its bytes, and its
    /// decoding and presentation times in seconds.
    fn compare(source: &Path, out: &Path, slack: f64) {
        let (a, b) = (read_packets(source), read_packets(out));
        assert_eq!(a.len(), b.len(), "{}", out.display());
        let (zero_a, zero_b) = (a[0].1[0].1, b[0].1[0].1);
        for ((kind, a), (_, b)) in a.iter().zip(&b) {
            assert_eq!(a.len(), b.len(), "{kind} of {}", out.display());
            for ((data, pts), (other, moved)) in a.iter().zip(b) {
                assert!(data == other, "{kind} of {}", out.display());
                let apart = ((pts - zero_a) - (moved - zero_b)).abs();
                assert!(apart <= slack, "{kind} of {}: {apart}", out.display());
            }
        }
    }

    #[test]
    fn packets_and_times_survive_every_pair_of_containers() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        // Matroska counts in milliseconds, so times move by up to one.
        for (source, name, slack) in [
            (clip(), "a.mp4", 0.0),
            (clip(), "a.mov", 0.0),
            (clip(), "a.mkv", 0.001),
            (at("a.mkv"), "b.mp4", 0.001),
            (at("a.mkv"), "b.mov", 0.001),
            (at("a.mkv"), "b.mkv", 0.001),
        ] {
            let out = at(name);
            let mut job = job(&source, &out);
            job.drop_source_subtitles = true;
            embed(&job, &|_, _| {}).unwrap();
            compare(&clip(), &out, slack + 1e-6);

            let info = crate::probe(&out).unwrap();
            let languages: Vec<_> = info
                .subtitles
                .iter()
                .map(|s| s.language.as_deref().unwrap_or_default())
                .collect();
            let hebrew = crate::read_subtitles(&out, 2).unwrap();
            assert_eq!(languages, ["eng", "por", "heb"], "{name}");
            assert_eq!(hebrew[0].text, "שלום", "{name}");
            let english = crate::read_subtitles(&out, 0).unwrap();
            assert_eq!(english.len(), 2, "{name}");
            assert_eq!(english[1].text, "Two\nlines", "{name}");
        }
    }

    #[test]
    fn matroska_tracks_carry_the_whole_language_tag() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out.mkv");
        embed(&job(&clip(), &out), &|_, _| {}).unwrap();
        let found = matroska::languages(&out).unwrap();
        assert_eq!(
            found.iter().flatten().collect::<Vec<_>>(),
            ["en", "pt-BR", "he"]
        );
    }
}
