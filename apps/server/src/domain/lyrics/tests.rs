use super::*;
use encoding_rs::{BIG5, GB18030, SHIFT_JIS};

const ASS: &str = "[Script Info]\nTitle: Song\n[V4+ Styles]\nFormat: Name, Fontname\nStyle: Default,Arial\n[Events]\nFormat: Layer, Start, End, Style, Text\n";

fn classify_bytes(bytes: &[u8], extension: &str) -> LyricState {
    analyze_bytes(bytes, extension).state
}

#[test]
fn classifies_empty_metadata_and_time_stamps_in_each_format() {
    for extension in EXTENSIONS {
        assert_eq!(classify_bytes(b"", extension), LyricState::Empty);
        assert_eq!(
            classify_bytes(b"", &extension.to_uppercase()),
            LyricState::Empty
        );
        assert_eq!(classify(" \u{feff}\t \r\n", extension), LyricState::Empty);
    }
    for (extension, text) in [
        (
            "lrc",
            "[ti:简单爱]\r[ar: artist]\r[offset:+1]\r[00:12.00]<00:12.20>",
        ),
        (
            "srt",
            "1\r\n00:00:12,100 --> 00:00:13,000\r\n<i>&nbsp;</i>\r\n\r\n2\r\n00:00:13,000 --> 00:00:14,000",
        ),
        (
            "vtt",
            "WEBVTT\nLanguage: zh\n\nNOTE credits\nnot cue content\n\nfirst\n00:00.000 --> 00:02.000 align:start\n<c>&lrm;</c>",
        ),
        (
            "ass",
            &format!("{ASS}Dialogue: 0,0:00:01.00,0:00:02.00,Default,{{\\i1}}\\h"),
        ),
    ] {
        assert_eq!(classify(text, extension), LyricState::Empty, "{extension}");
    }
}

#[test]
fn identifies_plain_line_and_word_timed_text() {
    for (extension, lyrics, expected) in [
        ("lrc", "纯音乐，请欣赏", LyricTiming::Plain),
        (
            "lrc",
            "[Singer: spoken] A line without timestamps.",
            LyricTiming::Plain,
        ),
        ("lrc", "[00:12.00][00:20.00]The refrain", LyricTiming::Line),
        (
            "lrc",
            "[00:12.00]<00:12.00>简单 <00:12.20>爱<00:12.50>",
            LyricTiming::Word,
        ),
        (
            "lrc",
            "[00:12.00]<00:12.00>简单 <00:12.00>爱",
            LyricTiming::Line,
        ),
        (
            "srt",
            "1\n00:00:12,100 --> 00:00:13,000 X1:0 X2:8\n<i>sing</i>",
            LyricTiming::Line,
        ),
        (
            "vtt",
            "WEBVTT\n\n00:12.000 --> 00:14.000\n<v Singer><00:12.100>one <00:13.200>two",
            LyricTiming::Word,
        ),
        (
            "ass",
            &format!("{ASS}Dialogue: 0,0:00:01.00,0:00:02.00,Default,{{\\k35}}one, {{\\kf40}}two"),
            LyricTiming::Word,
        ),
    ] {
        let analysis = analyze(lyrics, extension);
        assert_eq!(analysis.state, LyricState::Valid, "{extension}: {lyrics}");
        assert_eq!(analysis.timing, expected, "{extension}: {lyrics}");
    }
}

#[test]
fn damaged_and_unsupported_content_is_never_empty() {
    for (extension, text) in [
        ("lrc", "[ti:Song]\n[00:12.MISSING]"),
        ("lrc", "[00:12.23"),
        ("lrc", "[00:12.00]<00:12.bad>"),
        ("lrc", "[ti:Ti\u{fffd}le]\n[00:00.00]"),
        ("lrc", "[ti:CafÃ©]"),
        ("lrc", "[00:12.00]\0"),
        ("srt", "1\n00:00:12,100 -->"),
        ("srt", "2"),
        ("vtt", "WEBVTT\n\ncue\n00:00.000 --> 00:broken"),
        ("vtt", "WEBVTT\nunexpected text"),
        ("ass", "[Events]\nDialogue: invalid"),
        (
            "ass",
            &format!("{ASS}Dialogue: 0,0:00:01.00,0:00:02.00,Default,{{\\p1}}m 0 0 l 1 1"),
        ),
        ("txt", ""),
    ] {
        assert_eq!(
            classify(text, extension),
            LyricState::Unknown,
            "{extension}: {text}"
        );
    }
    for contents in [
        &b"\xef\xbb\xbf[ti:\xff]"[..],
        &b"\xff\xfe\x00\xd8"[..],
        &b"\xfe\xff\x00"[..],
        &b"\x00\x01\x00\xfe"[..],
    ] {
        assert_eq!(classify_bytes(contents, "lrc"), LyricState::Unknown);
    }
}

#[test]
fn lyricist_and_composer_credits_are_lrc_metadata() {
    let credits =
        "[ti:简单爱]\n[ar:歌手]\n[ly:作词人][lyricist:作词人]\n[Composer:作曲人]\n[00:01.00]";
    assert_eq!(classify(credits, "lrc"), LyricState::Empty);
    assert_eq!(
        classify(&format!("{credits}实际歌词"), "lrc"),
        LyricState::Valid
    );
    assert_eq!(classify("[ly:作词人", "lrc"), LyricState::Unknown);
}

#[test]
fn damaged_subtitle_structure_cannot_hide_text_as_metadata() {
    let dialogue = "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Actual words";
    for ass in [
        format!("[Script Info]\nTitle: Song\n{dialogue}"),
        format!("[V4+ Styles]\nFormat: Name, Fontname\n{dialogue}"),
        format!("[Script Info]\n[Events\n{dialogue}"),
    ] {
        assert_eq!(classify(&ass, "ass"), LyricState::Unknown);
    }
    let timing = "1\n00:00:01,000 --> 00:00:02,000";
    for tail in ["Lyrics:Hello", "X1:ActualWords", "X1:0 X1:2"] {
        assert_eq!(
            classify(&format!("{timing} {tail}"), "srt"),
            LyricState::Unknown
        );
    }
    assert_eq!(
        classify(&format!("{timing} X1:0 X2:8 Y1:0 Y2:9"), "srt"),
        LyricState::Empty
    );
    assert_eq!(
        classify(&format!("{timing}\nLyrics: Hello --> goodbye"), "srt"),
        LyricState::Valid
    );
    for vtt in [
        "WEBVTT\nLyrics:Hello",
        "WEBVTT\n\n00:01.000 --> 00:02.000 Lyrics:Hello",
        "WEBVTT\n\n00:01.000 --> 00:02.000 position:ActualWords",
        "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:90000,LOCAL:ActualWords",
        "WEBVTT\n\n00:01.000 --> 00:01.000",
        "WEBVTT\n\nNOTE\n00:00.000 --> 00:01.000\nActual words",
    ] {
        assert_eq!(classify(vtt, "vtt"), LyricState::Unknown);
    }
    assert_eq!(
        classify(
            "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:90000,LOCAL:00:00:00.000\n\n00:01.000 --> 00:02.000 vertical:rl line:0%,start position:50%,line-left align:start size:98% region:verse",
            "vtt"
        ),
        LyricState::Empty
    );
}

#[test]
fn decodes_utf_boms_and_ascii_framed_unmarked_utf16_strictly() {
    assert_eq!(classify_bytes(b"\xef\xbb\xbf", "lrc"), LyricState::Empty);
    assert_eq!(classify_bytes(b"\xfe\xff", "lrc"), LyricState::Empty);
    assert_eq!(classify_bytes(b"\xff\xfe", "lrc"), LyricState::Empty);
    let lrc = "[ti:简单爱]\n[00:12.00]纯音乐，请欣赏";
    for (bom, little_endian) in [(&b"\xff\xfe"[..], true), (&b"\xfe\xff"[..], false)] {
        let body: Vec<_> = lrc
            .encode_utf16()
            .flat_map(|word| {
                if little_endian {
                    word.to_le_bytes()
                } else {
                    word.to_be_bytes()
                }
            })
            .collect();
        assert_eq!(classify_bytes(&body, "lrc"), LyricState::Valid);
        assert_eq!(
            classify_bytes(&[bom, &body].concat(), "lrc"),
            LyricState::Valid
        );
        assert_eq!(
            classify_bytes(&[bom, &body[..body.len() - 1]].concat(), "lrc"),
            LyricState::Unknown
        );
    }
    let utf32 = [b"\0\0\xfe\xff".as_slice(), &u32::from('歌').to_be_bytes()].concat();
    assert_eq!(classify_bytes(&utf32, "lrc"), LyricState::Valid);
}

#[test]
fn decodes_common_legacy_text_and_preserves_ambiguous_input() {
    for (codec, label, lyric) in [
        (GB18030, "gb18030", "简单爱"),
        (BIG5, "big5", "繁體中文"),
        (SHIFT_JIS, "shift_jis", "こんにちは"),
    ] {
        let text = format!("[encoding:{label}]\n[ti:{lyric}]\n[00:10.00]{lyric}");
        let (bytes, _, replaced) = codec.encode(&text);
        assert!(!replaced);
        assert_eq!(classify_bytes(&bytes, "lrc"), LyricState::Valid, "{label}");
        let text = format!("[encoding:{label}]\n[ti:{lyric}]\n[00:10.00]");
        let (bytes, _, replaced) = codec.encode(&text);
        assert!(!replaced);
        assert_eq!(classify_bytes(&bytes, "lrc"), LyricState::Empty, "{label}");
    }
    assert_eq!(
        classify_bytes(b"[00:02]Caf\xe9 fran\xe7ais", "lrc"),
        LyricState::Valid
    );
    assert_eq!(
        analyze_bytes(b"[ti:\xa4\xa4]", "lrc").issue,
        Some(LyricIssue::AmbiguousEncoding)
    );
    assert_eq!(
        classify_bytes(b"[encoding:utf-8]\n[ti:\xff]", "lrc"),
        LyricState::Unknown
    );
    assert_eq!(classify_bytes(b"[ti:Caf\xe9]", "lrc"), LyricState::Unknown);
}

#[test]
fn truncated_reads_can_confirm_a_body_but_never_emptiness() {
    assert_eq!(
        analyze_prefix(b"[ti:Song]\n[00:12.00]", "lrc").state,
        LyricState::Unknown
    );
    assert_eq!(
        analyze_prefix(b"[00:12.00]Some lyrics\n", "lrc").state,
        LyricState::Valid
    );
    assert_eq!(
        analyze_prefix(b"\xef\xbb\xbf\xff", "lrc").state,
        LyricState::Unknown
    );
    assert_eq!(
        analyze_prefix(b"[00:12.00]Some lyrics\n[00:13.00]\xe4\xb8", "lrc").state,
        LyricState::Valid
    );
}

#[test]
fn classifies_a_mebibyte_without_rescanning_each_unclosed_marker() {
    const LIMIT: usize = 1024 * 1024;
    let mut text = "[ti:Song]\n[00:01.00]".to_owned();
    text.extend(std::iter::repeat_n(' ', LIMIT - text.len()));
    assert_eq!(classify_bytes(text.as_bytes(), "lrc"), LyricState::Empty);
    assert_eq!(
        analyze_prefix(text.as_bytes(), "lrc").state,
        LyricState::Unknown
    );
    let cut = format!("{}[00", " ".repeat(LIMIT - 3));
    assert_eq!(
        analyze_prefix(cut.as_bytes(), "lrc").state,
        LyricState::Unknown
    );
    let markup = "<&".repeat(LIMIT / 2);
    assert_eq!(classify_bytes(markup.as_bytes(), "lrc"), LyricState::Valid);
}

#[test]
fn groups_by_normalized_language_role_and_carrier() {
    let original = analyze("[la:zh]\n[00:00.00]简单爱", "lrc");
    let original_group = original
        .group(LyricCarrier::Sidecar, Some("简体"), None)
        .unwrap();
    assert_eq!(original_group.language.as_deref(), Some("zh-hans"));
    assert!(
        original
            .group(LyricCarrier::Sidecar, Some("en"), None)
            .is_none()
    );
    let alternate = analyze("[la:zh-Hant]\n[00:00.00]簡單愛", "lrc");
    let location = |analysis: &LyricAnalysis, carrier, kind| analysis.group(carrier, None, kind);
    let cases = [
        (
            alternate.group(LyricCarrier::Sidecar, Some("繁体"), None),
            LyricReason::DifferentLanguage,
        ),
        (
            original.group(LyricCarrier::Embedded, Some("zh-Hans"), None),
            LyricReason::DifferentCarrier,
        ),
        (
            original.group(
                LyricCarrier::Sidecar,
                Some("zh-CN"),
                Some(LyricKind::Translation),
            ),
            LyricReason::DifferentKind,
        ),
        (
            location(&original, LyricCarrier::Sidecar, None),
            LyricReason::DifferentLanguage,
        ),
        (None, LyricReason::UncertainGroup),
    ];
    for (other_group, reason) in cases {
        let result = compare(
            (&original, Some(&original_group)),
            (&alternate, other_group.as_ref()),
            LyricTrack::default(),
        );
        assert_eq!(
            result,
            LyricComparison {
                preferred: None,
                preserve_both: true,
                reason
            }
        );
    }
    let translation = analyze("[la:eng]\n[kind:translation]\nSimple love", "lrc");
    assert_eq!(
        translation.group(LyricCarrier::Embedded, Some("EN"), None),
        Some(LyricGroup {
            carrier: LyricCarrier::Embedded,
            language: Some("en".into()),
            kind: LyricKind::Translation
        })
    );
    assert!(
        translation
            .group(LyricCarrier::Embedded, None, Some(LyricKind::Lyrics))
            .is_none()
    );
}

fn compare_english(
    source: &LyricAnalysis,
    target: &LyricAnalysis,
    track: LyricTrack<'_>,
) -> LyricComparison {
    let source_group = source.group(LyricCarrier::Sidecar, Some("en"), None);
    let target_group = target.group(LyricCarrier::Sidecar, Some("en"), None);
    compare(
        (source, source_group.as_ref()),
        (target, target_group.as_ref()),
        track,
    )
}

#[test]
fn favors_valid_content_and_preserves_the_unknown_counterpart() {
    let valid = analyze("[00:01.00]Lyrics", "lrc");
    let empty = analyze("[ti:Record]\n[00:00.00]", "lrc");
    let unknown = analyze("[00:00.bad]", "lrc");
    assert_eq!(
        compare_english(&valid, &empty, LyricTrack::default()),
        LyricComparison {
            preferred: Some(LyricSide::Source),
            reason: LyricReason::ValidContent,
            preserve_both: false
        }
    );
    assert_eq!(
        compare_english(&unknown, &valid, LyricTrack::default()),
        LyricComparison {
            preferred: Some(LyricSide::Target),
            reason: LyricReason::UnknownContent,
            preserve_both: true
        }
    );
    assert_eq!(
        compare_english(&empty, &unknown, LyricTrack::default()).preferred,
        None
    );
}

#[test]
fn checks_track_and_timeline_before_prefering_precision() {
    let track = LyricTrack {
        title: Some("Song"),
        duration_ms: Some(40_000),
    };
    let correct = analyze("[ti:Ｓｏｎｇ]\n[00:32.00]one two", "lrc");
    let wrong_title = analyze(
        "[ti:Song (Live)]\n[00:02.00]<00:02.00>one<00:03.00>two",
        "lrc",
    );
    let wrong_time = analyze("[ti:Song]\n[03:32.00]<03:32.00>one<03:33.00>two", "lrc");
    assert_eq!(
        correct.fit(track),
        LyricFit {
            track: LyricTrackMatch::Matches,
            timeline: LyricTimeline::WithinDuration
        }
    );
    assert_eq!(
        wrong_time.fit(track).timeline,
        LyricTimeline::OutsideDuration
    );
    for (wrong, reason) in [
        (&wrong_title, LyricReason::TrackTitle),
        (&wrong_time, LyricReason::Timeline),
    ] {
        assert_eq!(
            compare_english(wrong, &correct, track),
            LyricComparison {
                preferred: Some(LyricSide::Target),
                reason,
                preserve_both: true
            }
        );
    }
    let conflicting = analyze("[ti:Song]\n[ti:Different]\nSome lyrics", "lrc");
    assert_eq!(
        conflicting.fit(track).track,
        LyricTrackMatch::ConflictingTitles
    );
    let reversed = analyze("[00:14.00]<00:15.00>one<00:14.10>two", "lrc");
    assert_eq!(reversed.fit(track).timeline, LyricTimeline::Inconsistent);
}

#[test]
fn suitability_requires_valid_content_without_title_or_timeline_conflicts() {
    let track = LyricTrack {
        title: Some("Song"),
        duration_ms: Some(10_000),
    };
    for (text, expected) in [
        ("Pure instrumental", true),
        ("[ti:Song]\n[00:01.00]Actual words", true),
        ("[ti:Other Song]\nActual words", false),
        ("[ti:Song]\n[ti:Other Song]\nActual words", false),
        ("[ti:Song]\n[00:24.00]Actual words", false),
        ("[offset:-3000]\n[00:02.00]Actual words", false),
        ("[00:03.00]Actual\n[00:01.00]Words", false),
        (
            "[00:01.00]<00:01.00>some<00:05.00>words\n[00:03.00]next line",
            false,
        ),
        ("[ti:Song]\n[00:01.00]", false),
        ("[ti:Song]\n[00:broken]", false),
    ] {
        assert_eq!(analyze(text, "lrc").suitable_for(track), expected, "{text}");
    }
    let before_audio = analyze("[offset:-3000]\n[00:02.00]Actual words", "lrc");
    assert!(!before_audio.suitable_for(LyricTrack::default()));
}

#[test]
fn precision_and_distinct_body_precede_target_tie_break() {
    let word = analyze("[00:03.00]<00:03.00>one <00:04.00>two", "lrc");
    let line = analyze("[00:03.00]one two", "lrc");
    let full = analyze("[00:03.00]one two\n[00:04.00]three", "lrc");
    let plain = analyze("one two\nthree\nfour", "lrc");
    let track = LyricTrack::default();
    for (left, right) in [(&word, &full), (&line, &plain)] {
        assert_eq!(
            compare_english(left, right, track),
            LyricComparison {
                preferred: Some(LyricSide::Source),
                reason: LyricReason::TimingPrecision,
                preserve_both: false
            }
        );
    }
    assert_eq!(
        compare_english(&line, &full, track).reason,
        LyricReason::Completeness
    );
    let padded = analyze(
        "[ar: padding]\n[00:03.00]One two!!!!!!!!!!!!!!!!\n[00:04.00]one TWO",
        "lrc",
    );
    assert_eq!(padded.completeness.distinct_lines, 1);
    assert_eq!(
        padded.completeness.distinct_characters,
        line.completeness.distinct_characters
    );
    assert_eq!(
        compare_english(&line, &padded, track),
        LyricComparison {
            preferred: Some(LyricSide::Target),
            reason: LyricReason::Equal,
            preserve_both: false
        }
    );
}

#[test]
fn requires_shared_body_evidence_for_two_undeclared_languages() {
    let plain = analyze("Simple love tonight\nHold on to me", "lrc");
    let timed = analyze(
        "[00:03.00]Simple love tonight\n[00:04.00]Hold on to me",
        "lrc",
    );
    let other = analyze("[00:03.00]简单爱\n[00:04.00]今晚等你", "lrc");
    let group = plain.group(LyricCarrier::Embedded, None, None).unwrap();
    let decide = |source| {
        compare(
            (source, Some(&group)),
            (&plain, Some(&group)),
            LyricTrack::default(),
        )
    };
    assert_eq!(decide(&timed).preferred, Some(LyricSide::Source));
    assert_eq!(
        decide(&other),
        LyricComparison {
            preferred: None,
            reason: LyricReason::UncertainLanguage,
            preserve_both: true
        }
    );
}

#[test]
fn undeclared_languages_with_shared_interjections_stay_separate() {
    let english = analyze("Hey\nNone of the lights were on\nYeah", "lrc");
    let chinese = analyze(
        "[00:01.00]Hey\n[00:02.00]黑夜里没有灯光\n[00:03.00]Yeah",
        "lrc",
    );
    let group = english.group(LyricCarrier::Sidecar, None, None).unwrap();
    assert_eq!(
        compare(
            (&chinese, Some(&group)),
            (&english, Some(&group)),
            LyricTrack::default()
        ),
        LyricComparison {
            preferred: None,
            reason: LyricReason::UncertainLanguage,
            preserve_both: true,
        }
    );
}
