use std::{path::Path, str::Chars};

use anyhow::{Context, Result, ensure};
use unicode_normalization::UnicodeNormalization;

use crate::domain::jobs::Job;

pub fn validate_ignore(patterns: &[String]) -> Result<()> {
    for pattern in patterns {
        Pattern::parse(pattern).with_context(|| format!("invalid ignore pattern {pattern:?}"))?;
    }
    Ok(())
}

pub(crate) struct Patterns(Vec<Pattern>);

impl Patterns {
    pub(crate) fn new(patterns: &[String]) -> Result<Self> {
        patterns
            .iter()
            .map(|pattern| Pattern::parse(pattern))
            .collect::<Result<_>>()
            .map(Self)
    }

    /// A directory rule also applies to everything beneath a matching entry.
    pub(crate) fn matches(&self, path: &str) -> bool {
        !self.0.is_empty() && self.matches_folded(&fold(path), true)
    }

    /// A trigger's file name must match the event itself, even for a relative glob.
    pub(crate) fn matches_file(&self, path: &str) -> bool {
        !self.0.is_empty() && self.matches_folded(&fold(path), false)
    }

    fn matches_folded(&self, path: &str, ancestors: bool) -> bool {
        self.0
            .iter()
            .any(|pattern| pattern.matches(path, ancestors))
    }
}

impl Job {
    /// Check a library-root-relative file or directory against the job's frozen scope.
    pub fn automation_ignores(&self, path: &str) -> bool {
        self.automation_ignore()(path)
    }

    /// Compile once for a traversal that checks many entries.
    pub(crate) fn automation_ignore(&self) -> impl Fn(&str) -> bool + use<> {
        let event_excluded = self.event_exclusion();
        let excluded = self
            .origin
            .as_ref()
            .map_or_else(Vec::new, |origin| origin.excluded_directories.clone());
        let patterns = Patterns::new(self.origin.as_ref().map_or(&[], |origin| &origin.ignore));
        let roots: Vec<_> = std::iter::once(self.directory.as_str())
            .chain(
                self.archive_music
                    .iter()
                    .flat_map(|options| options.target_directories()),
            )
            .map(fold)
            .collect();

        move |path| {
            if event_excluded(path) {
                return true;
            }
            if excluded
                .iter()
                .any(|root| relative_to(root, path).is_some())
            {
                return true;
            }
            let Ok(patterns) = &patterns else {
                // A persisted rule that bypassed validation must not authorize changes.
                return true;
            };
            if patterns.0.is_empty() {
                return false;
            }

            let path = fold(path);
            let matches = |relative| patterns.matches_folded(relative, true);
            let mut paths = roots
                .iter()
                .filter_map(|root| relative_to(root, &path))
                .peekable();
            if paths.peek().is_some() {
                paths.any(matches)
            } else {
                matches(&path)
            }
        }
    }
}

fn fold(value: &str) -> String {
    value.nfc().flat_map(char::to_lowercase).collect()
}

fn relative_to<'a>(root: &str, path: &'a str) -> Option<&'a str> {
    if root.is_empty() {
        Some(path)
    } else if root == path {
        Some("")
    } else {
        path.strip_prefix(root)?.strip_prefix('/')
    }
}

enum Pattern {
    Name {
        name: String,
        extension: Option<String>,
    },
    Component(Component),
    Relative(Vec<Component>),
}

impl Pattern {
    fn parse(pattern: &str) -> Result<Self> {
        ensure!(
            !pattern.trim().is_empty() && !pattern.contains(['\\', '\0']),
            "expected a nonempty relative glob"
        );
        let pattern = fold(pattern);
        let relative = pattern.contains('/') || pattern == "**";
        let text = pattern.strip_prefix("./").unwrap_or(&pattern);
        let text = text.strip_suffix('/').unwrap_or(text);
        ensure!(
            text.split('/').all(|part| !matches!(part, "" | "." | "..")),
            "expected slash-separated relative path components"
        );
        if relative {
            let components = text
                .split('/')
                .map(Component::parse)
                .collect::<Result<_>>()?;
            return Ok(Self::Relative(components));
        }
        match Component::parse(text)? {
            Component::Literal(name) => {
                let ext = name.strip_prefix('.').unwrap_or(&name);
                let extension = (!ext.is_empty() && ext.chars().all(char::is_alphanumeric))
                    .then(|| ext.to_owned());
                Ok(Self::Name { name, extension })
            }
            component => Ok(Self::Component(component)),
        }
    }

    fn matches(&self, path: &str, ancestors: bool) -> bool {
        let path = if ancestors || matches!(self, Self::Relative(_)) {
            path
        } else {
            path.rsplit_once('/').map_or(path, |(_, name)| name)
        };
        let mut components = path.split('/').filter(|part| !part.is_empty());
        match self {
            Self::Name { name, extension } => components.any(|part| {
                part == name
                    || extension.as_ref().is_some_and(|ext| {
                        Path::new(part)
                            .extension()
                            .is_some_and(|value| value == ext.as_str())
                    })
            }),
            Self::Component(component) => components.any(|part| component.matches(part)),
            Self::Relative(pattern) => {
                // Each state represents a matched prefix of the pattern.
                // Only directory rules can stop at a matching path prefix.
                let mut states = vec![false; pattern.len() + 1];
                states[0] = true;
                for (index, part) in pattern.iter().enumerate() {
                    states[index + 1] = states[index] && matches!(part, Component::Recursive);
                }
                for part in components {
                    if ancestors && states[pattern.len()] {
                        return true;
                    }
                    let mut previous = std::mem::replace(&mut states[0], false);
                    for (index, component) in pattern.iter().enumerate() {
                        let next = match component {
                            Component::Recursive => states[index] || states[index + 1],
                            component => previous && component.matches(part),
                        };
                        previous = std::mem::replace(&mut states[index + 1], next);
                    }
                }
                states[pattern.len()]
            }
        }
    }
}

enum Component {
    Literal(String),
    Glob(Vec<Token>),
    Recursive,
}

impl Component {
    fn parse(text: &str) -> Result<Self> {
        if text == "**" {
            return Ok(Self::Recursive);
        }
        if !text.contains(['*', '?', '[']) {
            return Ok(Self::Literal(text.to_owned()));
        }
        let mut chars = text.chars();
        let mut tokens = Vec::new();
        while let Some(ch) = chars.next() {
            let token = match ch {
                '*' => {
                    ensure!(
                        !chars.as_str().starts_with('*'),
                        "** must be a full path component"
                    );
                    Token::Star
                }
                '?' => Token::Any,
                '[' => Token::class(&mut chars)?,
                ch => Token::Literal(ch),
            };
            tokens.push(token);
        }
        Ok(Self::Glob(tokens))
    }

    fn matches(&self, part: &str) -> bool {
        let tokens = match self {
            Self::Literal(text) => return part == text,
            Self::Recursive => unreachable!("recursive glob is handled at path level"),
            Self::Glob(tokens) => tokens,
        };
        let mut states = vec![false; tokens.len() + 1];
        states[0] = true;
        for (index, token) in tokens.iter().enumerate() {
            states[index + 1] = states[index] && matches!(token, Token::Star);
        }
        for ch in part.chars() {
            let mut previous = std::mem::replace(&mut states[0], false);
            for (index, token) in tokens.iter().enumerate() {
                let next = match token {
                    Token::Star => states[index] || states[index + 1],
                    token => previous && token.matches(ch),
                };
                previous = std::mem::replace(&mut states[index + 1], next);
            }
        }
        states[tokens.len()]
    }
}

enum Token {
    Star,
    Any,
    Literal(char),
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
}

impl Token {
    fn class(chars: &mut Chars<'_>) -> Result<Self> {
        let negated = chars.as_str().starts_with(['!', '^']);
        if negated {
            chars.next();
        }
        let text = chars.as_str();
        // A closing bracket can be included as the first class member.
        let start = usize::from(text.starts_with(']'));
        let (members, rest) = text[start..]
            .split_once(']')
            .context("unclosed character class")?;
        let mut members = text[..start + members.len()].chars().peekable();
        let mut ranges = Vec::new();
        while let Some(first) = members.next() {
            let last = if members.peek() == Some(&'-') {
                members.next();
                if let Some(last) = members.next() {
                    ensure!(first <= last, "character class range runs backwards");
                    last
                } else {
                    ranges.push(('-', '-'));
                    first
                }
            } else {
                first
            };
            ranges.push((first, last));
        }
        *chars = rest.chars();
        Ok(Self::Class { negated, ranges })
    }

    fn matches(&self, ch: char) -> bool {
        match self {
            Self::Star | Self::Any => true,
            Self::Literal(literal) => ch == *literal,
            Self::Class { negated, ranges } => {
                ranges
                    .iter()
                    .any(|&(first, last)| (first..=last).contains(&ch))
                    != *negated
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::queued,
        domain::{jobs::JobKind, sources::JobOrigin},
    };

    fn ignores(pattern: &str, path: &str) -> Result<bool> {
        let mut job = queued(JobKind::Scan, "Inbox".to_owned())?;
        job.origin = Some(JobOrigin {
            ignore: vec![pattern.to_owned()],
            ..JobOrigin::default()
        });
        validate_ignore(&job.origin.as_ref().unwrap().ignore)?;
        Ok(job.automation_ignores(path))
    }

    #[test]
    fn matches_names_extensions_directories_and_relative_globs() -> Result<()> {
        for (pattern, path, expected) in [
            ("flac", "Inbox/Artist/SONG.FLAC", true),
            (".flac", "Inbox/Artist/SONG.FLAC", true),
            ("*.flac", "Inbox/SONG.FLAC", true),
            (".flac", "Inbox/SONG.FLAC.backup", false),
            ("cover.jpg", "Inbox/Artist/COVER.JPG", true),
            ("cover.jpg", "Inbox/Artist/BACKCOVER.JPG", false),
            ("#recycle/**", "Inbox/#RECYCLE", true),
            ("#recycle/**", "Inbox/#RECYCLE/Album/01.wav", true),
            ("#recycle/**", "Inbox/Album/#RECYCLE/01.wav", false),
            ("**/Scans/**", "Inbox/SCANS", true),
            ("**/Scans/**", "Inbox/A/Disc/SCANS/01.jpg", true),
            ("**/Scans/**", "Inbox/A/ScanStore/01.jpg", false),
            ("Cache/", "Inbox/CACHE/Track.wav", true),
            ("Cache/", "Inbox/Album/CACHE/Track.wav", false),
            ("./Only", "Inbox/A/Only/Track.wav", false),
            ("Älbum/[!A-C]?.wav", "Inbox/A\u{308}lbum/D1.WAV", true),
            ("Älbum/[!A-C]?.wav", "Inbox/Älbum/a1.wav", false),
            ("Meta/[*][?].txt", "Inbox/Meta/*?.txt", true),
        ] {
            assert_eq!(ignores(pattern, path)?, expected, "{pattern:?} / {path:?}");
        }
        Ok(())
    }

    #[test]
    fn event_file_patterns_require_a_complete_match() -> Result<()> {
        for glob in [
            "done",
            ".done",
            "*.done",
            "end.done",
            "**/END.done",
            "A/*.done",
        ] {
            let patterns = Patterns::new(&[glob.into()])?;
            assert!(patterns.matches_file("a/End.DONE"), "{glob}");
            assert!(!patterns.matches_file("a/End.DONE/song.wav"), "{glob}");
            assert!(patterns.matches("a/End.DONE/song.wav"), "{glob}");
        }
        let patterns = Patterns::new(&["**/Scans/**".into()])?;
        assert!(patterns.matches_file("a/SCANS/1/Front.jpg"));
        assert!(!patterns.matches_file("a/SCANS2/Front.jpg"));
        Ok(())
    }

    #[test]
    fn rejects_invalid_relative_globs_and_matches_long_patterns() -> Result<()> {
        for pattern in [
            "",
            " ",
            "/",
            "/absolute",
            "../up",
            "a/../b",
            "a//b",
            "a\\b",
            "x\0",
            "a**b",
            "[abc",
            "[z-a]",
        ] {
            assert!(
                validate_ignore(&[pattern.to_owned()]).is_err(),
                "{pattern:?}"
            );
        }
        let pattern = format!("{}z", "*a".repeat(32));
        let path = format!("Inbox/{}", "a".repeat(64));
        assert!(!ignores(&pattern, &path)?);
        let pattern = format!("{}z", "**/a/".repeat(24));
        let path = format!("Inbox/{}z", "a/".repeat(48));
        assert!(ignores(&pattern, &path)?);
        assert!(!ignores(&pattern, &format!("{path}q"))?);
        Ok(())
    }

    #[test]
    fn matches_source_and_target_relative_paths_and_literal_frozen_exclusions() -> Result<()> {
        let mut job = queued(JobKind::ArchiveMusic, "Inbox".to_owned())?;
        job.archive_music = Some(serde_json::from_value(serde_json::json!({
            "albums": {
                "destination": "Collection/Albums",
                "additional_directory": "Links",
                "unit_selection": {"strategy": "best", "disposition": "move_to_directory", "directory": "Holding"}
            },
            "tracks": {"destination": "Inbox/Tracks"}
        }))?);
        job.origin = Some(JobOrigin {
            ignore: vec![
                "private/**".into(),
                "Tracks/draft/**".into(),
                "Other/Archive/**".into(),
            ],
            excluded_directories: vec!["Inbox/Nested".into()],
            ..JobOrigin::default()
        });
        for path in [
            "Inbox/Private/01.wav",
            "Collection/Albums/Private/01.wav",
            "Links/Private/cover.jpg",
            "Holding/Private/01.wav",
            "Inbox/Tracks/Private/01.wav",
            "Inbox/Tracks/Draft/01.wav",
            "Other/Archive/old.wav",
            "Inbox/Nested",
            "Inbox/Nested/01.wav",
        ] {
            assert!(job.automation_ignores(path), "{path}");
        }
        for path in [
            "Collection/Albums/Live/01.wav",
            "Collection/AlbumsBackup/Private/01.wav",
            "Inbox/Nested Backups/01.wav",
            "Inbox/nested/01.wav",
        ] {
            assert!(!job.automation_ignores(path), "{path}");
        }
        job.origin = None;
        assert!(!job.automation_ignores("Inbox/Private/01.wav"));
        Ok(())
    }
}
