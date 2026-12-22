//! The shipped plugins' structural rules through the real extractor.
//!
//! Every plugin's fixtures live in `tests/fixtures/structural/<plugin id>/`, each source file
//! beside a `.facts` file holding the facts it must yield. Nothing here names a language: the
//! cases come from the plugins and the fixture directories. Set `CROSSCUT_BLESS=1` to write
//! the `.facts` files from what the extractor yields, then review the diff.
//!
//! Each dialect's `<dialect>.rules` file there pins its rules version to a hash of its query,
//! so a changed query cannot keep the version that keys facts the old one extracted.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crosscut_contracts::graph::{
    ExtractError, ExtractInput, ExtractionProfile, FactExtractor, FileFacts, ProfileChoice, Reach,
    Signature, SiteFacts, Through,
};
use crosscut_contracts::plugin::LanguagePlugin;
use crosscut_contracts::resource::{CancelSignal, Interruption, RequestContext};
use crosscut_contracts::source::{ContentId, WorkspacePath};
use crosscut_graph_tree_sitter::TreeSitterExtractor;

const CACHE: usize = 512 << 20;

/// Tree-sitter's heap is counted for the whole process, so these tests run one at a time to
/// measure only their own.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|held| held.into_inner())
}

struct Fixture {
    plugin: Arc<dyn LanguagePlugin>,
    path: PathBuf,
    relative: WorkspacePath,
    bytes: Vec<u8>,
}

pub(crate) fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/structural")
}

/// Every source file of every plugin's fixture directory, which must exist and hold some.
fn fixtures() -> Vec<Fixture> {
    let mut found = Vec::new();
    for plugin in crate::plugins::all() {
        let dir = root().join(&plugin.id().0);
        let mut files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap_or_else(|error| panic!("{}: {error}", dir.display()))
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|ext| ext != "facts" && ext != "rules")
            })
            .collect();
        files.sort();
        assert!(!files.is_empty(), "{} has no fixtures", dir.display());
        for path in files {
            let name = path.file_name().unwrap().to_str().unwrap().to_owned();
            let relative = WorkspacePath::new(&format!("src/{name}")).unwrap();
            assert!(plugin.recognizes(&relative), "{name} is not the plugin's");
            found.push(Fixture {
                plugin: plugin.clone(),
                bytes: std::fs::read(&path).unwrap(),
                path,
                relative,
            });
        }
    }
    found
}

fn content(bytes: &[u8]) -> ContentId {
    ContentId(*blake3::hash(bytes).as_bytes())
}

fn profile(extractor: &TreeSitterExtractor, fixture: &Fixture) -> ExtractionProfile {
    match extractor.profile(&fixture.plugin.id(), &fixture.relative) {
        ProfileChoice::Rules(profile) => profile,
        other => panic!("{}: {other:?}", fixture.path.display()),
    }
}

fn extract(
    extractor: &TreeSitterExtractor,
    profile: &ExtractionProfile,
    bytes: &[u8],
    previous: Option<ContentId>,
) -> FileFacts {
    extractor
        .extract(
            &RequestContext::background(),
            profile,
            ExtractInput {
                content: content(bytes),
                bytes,
                previous,
            },
        )
        .unwrap_or_else(|error| panic!("{error:?}"))
}

/// Row and column, from one, of a byte offset: stable when a checkout converts line endings.
pub(crate) fn position(bytes: &[u8], at: u32) -> String {
    let before = &bytes[..at as usize];
    let row = before.iter().filter(|&&b| b == b'\n').count() + 1;
    let column = before.len()
        - before
            .iter()
            .rposition(|&b| b == b'\n')
            .map_or(0, |n| n + 1)
        + 1;
    format!("{row}:{column}")
}

/// What a definition's text says beyond its name and place; nothing for the default.
pub(crate) fn signature(signature: &Signature) -> String {
    let mut out = String::new();
    if signature.declares {
        out.push_str(" declares");
    }
    if let Some(arity) = signature.parameters {
        match arity.most {
            Some(most) if most == arity.least => write!(out, " takes {most}"),
            Some(most) => write!(out, " takes {}-{most}", arity.least),
            None => write!(out, " takes {}+", arity.least),
        }
        .unwrap();
    }
    if let Some(name) = &signature.of_type {
        write!(out, " of {name}").unwrap();
    }
    if let Some(types) = &signature.types
        && !types.is_empty()
    {
        let types: Vec<&str> = types.iter().map(|each| each.text.as_str()).collect();
        write!(out, " ({})", types.join(", ")).unwrap();
    }
    if !signature.qualifiers.is_empty() {
        write!(out, " {}", signature.qualifiers).unwrap();
    }
    if signature.overriding {
        out.push_str(" overriding");
    }
    out
}

/// What a reference's surroundings say of what it means; nothing for the default.
fn site(site: &SiteFacts) -> String {
    let mut out = String::new();
    if let Some(given) = site.arguments {
        write!(out, " giving {given}").unwrap();
    }
    out.push_str(&through(&site.through));
    if !site.types.is_empty() {
        let types: Vec<String> = site.types.iter().map(through).collect();
        write!(out, " with [{}]", types.join(",")).unwrap();
    }
    out
}

fn through(of: &Through) -> String {
    let mut out = String::new();
    match of {
        Through::Unknown => {}
        Through::Bare => out.push_str(" bare"),
        Through::Own => out.push_str(" through its own"),
        Through::Untyped => out.push_str(" through a value"),
        Through::Named(name) => write!(out, " through {name}").unwrap(),
        Through::Given(name, arguments, of) => {
            write!(out, " through what {name}").unwrap();
            if let Some(count) = arguments {
                write!(out, "/{count}").unwrap();
            }
            out.push_str(" gives");
            out.push_str(&through(of));
        }
        Through::Pointer(of) => {
            out.push_str(" pointer");
            out.push_str(&through(of));
        }
        Through::Pointee(of) => {
            out.push_str(" pointee");
            out.push_str(&through(of));
        }
        Through::Value(name) => write!(out, " through value {name:?}").unwrap(),
    }
    out
}

/// The facts as text, checking that every name is the text at its range and on its line.
/// A definition shows the lines its body spans, numbered from 1, and the definition holding
/// it, which may name it from outside its body (`FileFacts::containers`).
fn render(bytes: &[u8], facts: &FileFacts) -> String {
    let mut out = String::new();
    let holders = facts.containers();
    let name_of = |index: Option<u32>| {
        index.map_or("-".to_owned(), |i| {
            facts.definitions[i as usize].name.clone()
        })
    };
    for (definition, holders) in facts.definitions.iter().zip(&holders) {
        let range = definition.name_range;
        assert_eq!(
            &bytes[range.start as usize..range.end as usize],
            definition.name.as_bytes()
        );
        assert!(
            definition.body_range.start <= range.start && range.end <= definition.body_range.end
        );
        let at = position(bytes, range.start);
        assert_eq!(
            at.split(':').next(),
            Some((definition.name_line + 1).to_string().as_str()),
            "{}'s line",
            definition.name
        );
        let lines = definition.body_lines;
        assert!(lines.first <= definition.name_line && definition.name_line <= lines.last);
        writeln!(
            out,
            "def {:?} {} at {} lines {}-{} in {}{}",
            definition.kind,
            definition.name,
            at,
            lines.first + 1,
            lines.last + 1,
            holders.last().map_or("-", String::as_str),
            signature(&definition.signature)
        )
        .unwrap();
    }
    for reference in &facts.references {
        let range = reference.range;
        assert_eq!(
            &bytes[range.start as usize..range.end as usize],
            reference.name.as_bytes()
        );
        let at = position(bytes, range.start);
        assert_eq!(
            at.split(':').next(),
            Some((reference.line + 1).to_string().as_str()),
            "{}'s line",
            reference.name
        );
        writeln!(
            out,
            "ref {:?}{} {} at {} in {}{}",
            reference.kind,
            match reference.reach {
                Reach::Any => "",
                Reach::Member => " member",
                Reach::Type => " type",
            },
            reference.name,
            at,
            name_of(reference.enclosing),
            site(&reference.site)
        )
        .unwrap();
    }
    for range in &facts.error_ranges {
        writeln!(out, "error at {}", position(bytes, range.start)).unwrap();
    }
    out
}

#[test]
fn every_shipped_dialect_compiles_and_every_fixture_yields_its_recorded_facts() {
    let _serial = serial();
    let plugins = crate::plugins::all();
    let extractor = TreeSitterExtractor::new(&plugins, CACHE);
    for plugin in &plugins {
        let rules = plugin.structural_rules();
        assert!(!rules.is_empty(), "{} has no structural rules", plugin.id());
        for rule in rules {
            for extension in &rule.extensions {
                let path = WorkspacePath::new(&format!("a.{extension}")).unwrap();
                assert!(
                    matches!(
                        extractor.profile(&plugin.id(), &path),
                        ProfileChoice::Rules(_)
                    ),
                    "{} {}: {:?}",
                    plugin.id(),
                    rule.dialect,
                    extractor.profile(&plugin.id(), &path)
                );
            }
        }
    }
    let bless = std::env::var_os("CROSSCUT_BLESS").is_some();
    let mut mismatches = Vec::new();
    for fixture in fixtures() {
        let profile = profile(&extractor, &fixture);
        let rendered = render(
            &fixture.bytes,
            &extract(&extractor, &profile, &fixture.bytes, None),
        );
        let expected_path = fixture.path.with_extension(format!(
            "{}.facts",
            fixture.path.extension().unwrap().to_str().unwrap()
        ));
        if bless {
            std::fs::write(&expected_path, &rendered).unwrap();
            continue;
        }
        let expected = std::fs::read_to_string(&expected_path)
            .unwrap_or_default()
            .replace("\r\n", "\n");
        if expected != rendered {
            mismatches.push(format!(
                "{}:\n--- expected\n{expected}--- got\n{rendered}",
                fixture.path.display()
            ));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// What a dialect's facts depend on beside its grammar, as one text: its query, each
/// injection's, and its other rules where it has any. One with a query alone is that query.
fn queries(rule: &crosscut_contracts::graph::StructuralRules) -> String {
    let mut text = rule.tags_query.clone();
    for injection in &rule.injections {
        write!(
            text,
            "\n;; injection {}\n{}",
            injection.node, injection.tags_query
        )
        .unwrap();
    }
    for pattern in &rule.blanked {
        write!(text, "\n;; blanked {pattern}").unwrap();
    }
    for holder in &rule.holders {
        write!(text, "\n;; holder {holder}").unwrap();
    }
    if rule.parameters != Default::default() {
        write!(text, "\n;; {:?}", rule.parameters).unwrap();
    }
    text
}

/// Facts are stored under the rules version, so a query that changes without it would serve
/// the old query's facts as the new one's. Blessing records a new hash only with a new version.
#[test]
fn every_dialect_pins_its_rules_version_to_its_query() {
    let bless = std::env::var_os("CROSSCUT_BLESS").is_some();
    let mut mismatches = Vec::new();
    for plugin in crate::plugins::all() {
        for rule in plugin.structural_rules() {
            let path = root()
                .join(&plugin.id().0)
                .join(format!("{}.rules", rule.dialect));
            let recorded = std::fs::read_to_string(&path).unwrap_or_default();
            let expected = format!(
                "rules_version {}\nquery {}\n",
                rule.rules_version,
                blake3::hash(queries(&rule).replace("\r\n", "\n").as_bytes())
            );
            let recorded = recorded.replace("\r\n", "\n");
            if recorded == expected {
                continue;
            }
            let same_version = recorded
                .lines()
                .next()
                .is_some_and(|line| line == expected.lines().next().unwrap());
            if bless && !same_version {
                std::fs::write(&path, &expected).unwrap();
            } else {
                mismatches.push(format!(
                    "{}: the query changed, so its rules version must too\n--- recorded\n{recorded}--- now\n{expected}",
                    path.display()
                ));
            }
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

/// A deterministic sequence of versions of `bytes` that mostly breaks it: deletions,
/// insertions of the file's own text elsewhere, a line duplicated, a line removed, typing one
/// character at a time, and back to the start.
fn versions(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = |below: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % below.max(1) as u64) as usize
    };
    let mut current = bytes.to_vec();
    let mut out = Vec::new();
    for step in 0..60 {
        let len = current.len();
        match step % 6 {
            0 => {
                let start = next(len);
                let end = (start + next(40)).min(len);
                current.drain(start..end);
            }
            1 => {
                let from = next(len);
                let piece: Vec<u8> = current[from..(from + next(60)).min(len)].to_vec();
                let at = next(len);
                current.splice(at..at, piece);
            }
            2 => {
                let lines: Vec<&[u8]> = current.split_inclusive(|&b| b == b'\n').collect();
                let pick = next(lines.len());
                let mut copy: Vec<u8> = Vec::new();
                for (i, line) in lines.iter().enumerate() {
                    copy.extend_from_slice(line);
                    if i == pick {
                        copy.extend_from_slice(line);
                    }
                }
                current = copy;
            }
            3 => {
                let lines: Vec<&[u8]> = current.split_inclusive(|&b| b == b'\n').collect();
                let pick = next(lines.len());
                current = lines
                    .iter()
                    .enumerate()
                    .filter(|&(i, _)| i != pick)
                    .flat_map(|(_, line)| line.iter().copied())
                    .collect();
            }
            4 => {
                let at = next(len);
                for &byte in b"x1(" {
                    current.insert(at.min(current.len()), byte);
                    out.push(current.clone());
                }
                continue;
            }
            _ => current = bytes.to_vec(),
        }
        // Keep it valid UTF-8 so names stay comparable as text.
        current = String::from_utf8_lossy(&current).into_owned().into_bytes();
        out.push(current.clone());
    }
    out
}

/// Versions of `bytes` that stay valid code in any language: one letter of a name the facts
/// found changed at a time, then spaces added beside spaces.
fn valid_versions(bytes: &[u8], facts: &FileFacts) -> Vec<Vec<u8>> {
    let letters: Vec<usize> = facts
        .definitions
        .iter()
        .map(|d| d.name_range)
        .chain(facts.references.iter().map(|r| r.range))
        .flat_map(|range| range.start as usize..range.end as usize)
        .filter(|&at| bytes[at].is_ascii_alphabetic())
        .collect();
    let mut current = bytes.to_vec();
    let mut out = Vec::new();
    for (step, &at) in letters
        .iter()
        .step_by(letters.len().div_ceil(60).max(1))
        .enumerate()
    {
        current[at] = if step % 2 == 0 { b'q' } else { b'Q' };
        out.push(current.clone());
    }
    for step in 0..30 {
        let spaces: Vec<usize> = (0..current.len()).filter(|&i| current[i] == b' ').collect();
        if spaces.is_empty() {
            break;
        }
        let at = spaces[(step * 7919) % spaces.len()];
        current.insert(at, b' ');
        out.push(current.clone());
    }
    out
}

/// Each version is parsed incrementally from the tree of the one before, unless that tree
/// has errors, and must yield exactly what a fresh parse does, including the error ranges of
/// the broken versions.
#[test]
fn incremental_parses_yield_what_fresh_parses_do_across_every_dialect() {
    let _serial = serial();
    let plugins = crate::plugins::all();
    let incremental = TreeSitterExtractor::new(&plugins, CACHE);
    let fresh = TreeSitterExtractor::new(&plugins, 0);
    let mut versions_run = 0;
    let mut steps = 0;
    let mut clean = 0;
    for fixture in fixtures() {
        let profile = profile(&incremental, &fixture);
        let mut previous = fixture.bytes.clone();
        let mut previous_broken = !extract(&incremental, &profile, &previous, None)
            .error_ranges
            .is_empty();
        let original = extract(&fresh, &profile, &fixture.bytes, None);
        let sequence = versions(&fixture.bytes)
            .into_iter()
            .chain([fixture.bytes.clone()])
            .chain(valid_versions(&fixture.bytes, &original));
        for version in sequence {
            let before = incremental.stats();
            let reused = extract(&incremental, &profile, &version, Some(content(&previous)));
            let expected = extract(&fresh, &profile, &version, None);
            if version != previous {
                let after = incremental.stats();
                // A parse started from a previous tree without errors; one whose result had
                // errors was then repeated afresh.
                let started = after.incremental_parses + after.recovered_parses
                    - before.incremental_parses
                    - before.recovered_parses;
                assert_eq!(
                    started,
                    u64::from(!previous_broken),
                    "{}: version {versions_run} started from the previous tree: {}",
                    fixture.path.display(),
                    started == 1
                );
                versions_run += 1;
                steps += started;
                clean += after.incremental_parses - before.incremental_parses;
            }
            assert_eq!(
                render(&version, &reused),
                render(&version, &expected),
                "{}: version {versions_run}:\n{}",
                fixture.path.display(),
                String::from_utf8_lossy(&version)
            );
            assert_eq!(reused, expected);
            previous_broken = !reused.error_ranges.is_empty();
            previous = version;
        }
    }
    // A version after a broken one parses afresh, so fewer start from a tree than run.
    eprintln!("{versions_run} versions, {steps} from a tree, {clean} kept it");
    assert!(versions_run > 700, "only {versions_run} versions ran");
    assert!(
        steps > 300,
        "only {steps} of {versions_run} versions started from a tree"
    );
    assert!(
        clean > 100,
        "only {clean} of {steps} incremental parses kept their tree"
    );
    let stats = fresh.stats();
    assert_eq!((stats.incremental_parses, stats.cached_trees), (0, 0));
}

/// Kept trees are bounded by Tree-sitter's measured heap plus their source, and a tree with
/// errors is not kept. The budget holds
/// any two of the fixtures' large trees but not all of them: after each extraction the kept
/// trees fit it and at least two are kept, the newest survive, and the oldest, evicted, means
/// a fresh parse with the same facts.
#[test]
#[ignore = "an acceptance gate: run by `scripts/check.ps1 -Acceptance`"]
fn the_tree_cache_keeps_within_its_budget_and_an_evicted_tree_means_a_fresh_parse() {
    let _serial = serial();
    let plugins = crate::plugins::all();
    // Each about 400 KB, so its tree outweighs what parsing leaves behind.
    let large = |fixture: &Fixture| fixture.bytes.repeat(400 * 1024 / fixture.bytes.len() + 1);
    // A tree with errors is never the start of a parse, so it is not kept at all.
    let (fixtures, broken): (Vec<_>, Vec<_>) = fixtures().into_iter().partition(|fixture| {
        let probe = TreeSitterExtractor::new(&plugins, 0);
        extract(&probe, &profile(&probe, fixture), &fixture.bytes, None)
            .error_ranges
            .is_empty()
    });
    assert!(fixtures.len() > 2 && !broken.is_empty());
    let keeper = TreeSitterExtractor::new(&plugins, CACHE);
    for fixture in &broken {
        extract(&keeper, &profile(&keeper, fixture), &large(fixture), None);
        assert_eq!(keeper.stats().cached_trees, 0, "{}", fixture.path.display());
    }
    drop(keeper);
    let mut base = 0;
    let mut largest = 0;
    for fixture in &fixtures {
        let probe = TreeSitterExtractor::new(&plugins, CACHE);
        let before = probe.stats();
        base = base.max(before.tree_sitter_heap_bytes);
        extract(&probe, &profile(&probe, fixture), &large(fixture), None);
        let after = probe.stats();
        assert_eq!(after.cached_trees, 1);
        largest = largest.max(
            after.tree_sitter_heap_bytes + after.cached_source_bytes
                - before.tree_sitter_heap_bytes,
        );
    }
    let budget = base + 2 * largest + largest / 4;
    let bounded = TreeSitterExtractor::new(&plugins, budget);
    let mut most = 0;
    for (at, fixture) in fixtures.iter().enumerate() {
        extract(&bounded, &profile(&bounded, fixture), &large(fixture), None);
        let stats = bounded.stats();
        assert!(
            stats.tree_sitter_heap_bytes + stats.cached_source_bytes <= budget,
            "over budget {budget} after {at}: {stats:?}"
        );
        assert!(
            stats.cached_trees >= (at + 1).min(2),
            "after {at}: {stats:?}"
        );
        most = most.max(stats.cached_trees);
    }
    assert!(
        most < fixtures.len(),
        "every tree was kept under {budget}: {:?}",
        bounded.stats()
    );
    let reparse = |fixture: &Fixture| {
        let profile = profile(&bounded, fixture);
        let old = large(fixture);
        let mut edited = old.clone();
        edited.extend_from_slice(
            b"
",
        );
        let before = bounded.stats();
        let facts = extract(&bounded, &profile, &edited, Some(content(&old)));
        let after = bounded.stats();
        let probe = TreeSitterExtractor::new(&plugins, 0);
        assert_eq!(facts, extract(&probe, &profile, &edited, None));
        after.incremental_parses + after.recovered_parses
            > before.incremental_parses + before.recovered_parses
    };
    // The newest tree is reused; the oldest went first and is parsed afresh.
    assert!(
        reparse(fixtures.last().unwrap()),
        "the newest tree was evicted"
    );
    assert!(!reparse(&fixtures[0]), "the oldest tree was kept");
}

/// Cancelled from its second check on: the extractor's check before it starts passes, so the
/// cancellation lands in the parser's progress callback.
struct CancelledOnceStarted(AtomicUsize);

impl CancelSignal for CancelledOnceStarted {
    fn is_cancelled(&self) -> bool {
        self.0.fetch_add(1, Ordering::Relaxed) > 0
    }

    fn cancelled(&self) -> crosscut_contracts::BoxFuture<'_, ()> {
        Box::pin(std::future::pending())
    }
}

#[test]
fn a_cancelled_extraction_stops_and_the_extractor_serves_the_next_one() {
    let _serial = serial();
    let plugins = crate::plugins::all();
    let extractor = TreeSitterExtractor::new(&plugins, CACHE);
    // Cancel the parse of one file, then parse another of the same dialect first, so a parser
    // left mid-parse would carry on with the cancelled file's state.
    let all = fixtures();
    let fixture = &all[1];
    assert_eq!(fixture.plugin.id(), all[0].plugin.id());
    assert_ne!(fixture.bytes, all[0].bytes);
    let profile = profile(&extractor, fixture);
    // Large enough that the parser reports progress before it finishes.
    let big: Vec<u8> = fixture.bytes.repeat(400);
    let mut cx = RequestContext::background();
    let signal = Arc::new(CancelledOnceStarted(AtomicUsize::new(0)));
    cx.cancel = signal.clone();
    let result = extractor.extract(
        &cx,
        &profile,
        ExtractInput {
            content: content(&big),
            bytes: &big,
            previous: None,
        },
    );
    assert_eq!(
        result,
        Err(ExtractError::Interrupted(Interruption::Cancelled))
    );
    assert!(
        signal.0.load(Ordering::Relaxed) >= 2,
        "the parse never checked the request"
    );
    assert_eq!(
        extractor.stats().fresh_parses,
        0,
        "the cancelled parse finished"
    );
    // A parser stopped part-way is reset before it parses anything else: every other file,
    // whatever its dialect, parses as it would in a new extractor.
    let fresh = TreeSitterExtractor::new(&plugins, 0);
    for other in fixtures() {
        let profile = self::profile(&extractor, &other);
        assert_eq!(
            extract(&extractor, &profile, &other.bytes, None),
            extract(&fresh, &profile, &other.bytes, None),
            "{}",
            other.path.display()
        );
    }
}

/// Fresh against incremental extraction of real files, in release mode:
/// `CROSSCUT_MEASURE_FILES` is a semicolon-separated list of files a shipped plugin owns.
/// For each, a fresh extraction, then twenty one-byte edits at spread positions, each parsed
/// from the tree of the version before. Reports the median of each.
#[test]
#[ignore = "measures named files; run with --release --ignored --nocapture"]
fn measure_incremental_extraction() {
    let _serial = serial();
    let plugins = crate::plugins::all();
    let files = std::env::var("CROSSCUT_MEASURE_FILES").expect("CROSSCUT_MEASURE_FILES");
    for file in files.split(';').filter(|f| !f.is_empty()) {
        let bytes = std::fs::read(file).unwrap();
        let name = std::path::Path::new(file)
            .file_name()
            .unwrap()
            .to_str()
            .unwrap();
        let relative = WorkspacePath::new(&format!("src/{name}")).unwrap();
        let plugin = plugins
            .iter()
            .find(|p| p.recognizes(&relative))
            .expect("an owner");
        let fixture = Fixture {
            plugin: plugin.clone(),
            path: file.into(),
            relative,
            bytes: bytes.clone(),
        };
        let median = |mut samples: Vec<std::time::Duration>| {
            samples.sort();
            samples[samples.len() / 2]
        };
        let mut fresh = Vec::new();
        let mut fresh_parse = Vec::new();
        for _ in 0..7 {
            let extractor = TreeSitterExtractor::new(&plugins, 0);
            let profile = profile(&extractor, &fixture);
            let started = std::time::Instant::now();
            extract(&extractor, &profile, &bytes, None);
            fresh.push(started.elapsed());
            fresh_parse.push(extractor.stats().parse_time);
        }
        let extractor = TreeSitterExtractor::new(&plugins, CACHE);
        let profile = profile(&extractor, &fixture);
        extract(&extractor, &profile, &bytes, None);
        let mut previous = bytes.clone();
        let mut incremental = Vec::new();
        let mut incremental_parse = Vec::new();
        for step in 0..20 {
            let mut next = previous.clone();
            let spaces: Vec<usize> = (0..next.len()).filter(|&i| next[i] == b' ').collect();
            next.insert(spaces[(step * spaces.len()) / 20], b' ');
            let before = extractor.stats();
            let started = std::time::Instant::now();
            extract(&extractor, &profile, &next, Some(content(&previous)));
            incremental.push(started.elapsed());
            let after = extractor.stats();
            assert_eq!(after.incremental_parses, before.incremental_parses + 1);
            incremental_parse.push(after.parse_time - before.parse_time);
            previous = next;
        }
        let stats = extractor.stats();
        println!(
            "{name}: {} bytes; fresh {:?} (parse {:?}); incremental {:?} (parse {:?}); heap {} bytes",
            bytes.len(),
            median(fresh),
            median(fresh_parse),
            median(incremental),
            median(incremental_parse),
            stats.tree_sitter_heap_bytes
        );
    }
}

/// A shipped plugin with its query changed, to see the extractor refuse it.
struct EditedRules {
    inner: Arc<dyn LanguagePlugin>,
    extra: &'static str,
}

impl LanguagePlugin for EditedRules {
    fn id(&self) -> crosscut_contracts::plugin::LanguageId {
        self.inner.id()
    }
    fn display_name(&self) -> String {
        self.inner.display_name()
    }
    fn recognizes(&self, path: &WorkspacePath) -> bool {
        self.inner.recognizes(path)
    }
    fn capabilities(&self) -> crosscut_contracts::capability::CapabilitySet {
        self.inner.capabilities()
    }
    fn structural_rules(&self) -> Vec<crosscut_contracts::graph::StructuralRules> {
        let mut rules = self.inner.structural_rules();
        for rule in &mut rules {
            rule.tags_query.push_str(self.extra);
        }
        rules
    }
    fn walk_exclusions(&self) -> Vec<crosscut_contracts::plugin::WalkExclusion> {
        self.inner.walk_exclusions()
    }
    fn check_settings(
        &self,
        table: &crosscut_contracts::settings::SettingValue,
    ) -> Vec<crosscut_contracts::settings::SettingsProblem> {
        self.inner.check_settings(table)
    }
    fn architecture(&self) -> crosscut_contracts::analysis::ArchitectureRules {
        crosscut_contracts::analysis::ArchitectureRules::default()
    }

    fn projects(&self) -> Option<&dyn crosscut_contracts::project::ProjectDiscovery> {
        None
    }
    fn semantic(&self) -> Option<&dyn crosscut_contracts::semantic::SemanticBackend> {
        None
    }
}

/// Rules the extractor would misread are refused with the reason, for that plugin's files
/// only: an unknown capture, a predicate it does not interpret, and a query that does not
/// compile.
#[test]
fn rules_the_extractor_cannot_interpret_are_unavailable_with_the_reason() {
    let _serial = serial();
    let fixture = &fixtures()[0];
    for (extra, reason) in [
        ("\n(_) @doc\n", "unknown capture @doc"),
        (
            "\n((_) @name @reference.calls (#strip! @name \"x\"))\n",
            "#strip!",
        ),
        (
            "\n((_) @name @reference.calls (#set! kind \"x\"))\n",
            "#set!",
        ),
        ("\n(no_such_node) @name\n", "does not compile"),
    ] {
        let edited: Arc<dyn LanguagePlugin> = Arc::new(EditedRules {
            inner: fixture.plugin.clone(),
            extra,
        });
        let mut plugins = crate::plugins::all();
        plugins.retain(|plugin| plugin.id() != edited.id());
        plugins.push(edited.clone());
        let extractor = TreeSitterExtractor::new(&plugins, 0);
        match extractor.profile(&edited.id(), &fixture.relative) {
            ProfileChoice::Unavailable(why) => assert!(why.contains(reason), "{why}"),
            other => panic!("{extra}: {other:?}"),
        }
        // Every other plugin's rules still apply.
        for other in fixtures().iter().filter(|f| f.plugin.id() != edited.id()) {
            profile(&extractor, other);
        }
    }
}
