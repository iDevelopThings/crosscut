//! The plan's workload as an ignored run that prints what it measured, as evidence rather
//! than an assertion. Run with
//! `cargo test -p crosscut-sqlite --release -- --ignored scale_ --nocapture`.
//!
//! Repository X has a base of 50,000 files, each with 40 definitions and 150 references
//! of names drawn from a skewed distribution, and 8 workspaces with 300-file overlays.
//! Repository Y has a base of 5,000 such files and one workspace with a 30-file overlay.
//! Lookups run in Y's workspace twice: with the store otherwise idle, and while a
//! background thread keeps amending an X workspace, posting its names and collecting its
//! old revisions.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crosscut_contracts::graph::{
    DefinitionFact, EdgeKind, FileFacts, Reach, ReferenceFact, SymbolKind,
};
use crosscut_contracts::revision::{FileChange, FileEntry};
use crosscut_contracts::scope::WorkspaceId;
use crosscut_contracts::source::ByteRange;
use crosscut_contracts::store::{
    BATCH_LIMIT, IndexTarget, NameMatch, Overlay, PAGE_LIMIT, Publication,
};

use crate::support::{Scratch, base_key, content, cx, path, profile, register, rev};

const X_FILES: u32 = 50_000;
const Y_FILES: u32 = 5_000;
const DEFS: u32 = 40;
const REFS: u32 = 150;
const WORKSPACES: u128 = 8;
const OVERLAY: u32 = 300;
const VOCABULARY: f64 = 50_000.0;
/// Files per `put_many`: 300 × 190 rows stays under `FACT_ROW_LIMIT`.
const FACTS_BATCH: usize = 300;
const CALLS: usize = 1_000;
/// Workspace IDs: X's are 1..=8, the background writer's is 20, Y's is 30.
const BACKGROUND: u128 = 20;
const Y_WORKSPACE: u128 = 30;

/// A deterministic xorshift generator.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// A rank in `0..VOCABULARY`, log-uniform, so rank 0 is about 6% of all draws.
    fn rank(&mut self) -> u64 {
        let u = (self.next() >> 11) as f64 / (1u64 << 53) as f64;
        (VOCABULARY.powf(u) - 1.0) as u64
    }
}

/// The name of rank `rank`: mixed-case letters scrambled from the rank, so prefixes spread.
fn name(rank: u64) -> String {
    let mut x = rank.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut out = String::new();
    for i in 0..8 {
        let letter = b'a' + (x % 26) as u8;
        out.push(if i == 0 && x.is_multiple_of(3) {
            letter.to_ascii_uppercase() as char
        } else {
            letter as char
        });
        x /= 26;
    }
    out.push_str(&rank.to_string());
    out
}

fn facts(rng: &mut Rng) -> FileFacts {
    let r = |start: u32| ByteRange {
        start,
        end: start + 4,
    };
    FileFacts {
        definitions: (0..DEFS)
            .map(|i| DefinitionFact {
                name: name(rng.rank()),
                kind: if i % 4 == 0 {
                    SymbolKind::Type
                } else {
                    SymbolKind::Function
                },
                name_range: r(i * 100),
                body_range: ByteRange {
                    start: i * 100,
                    end: i * 100 + 90,
                },
                name_line: i * 5,
                body_lines: crosscut_contracts::source::LineSpan {
                    first: i * 5,
                    last: i * 5 + 4,
                },
                container: None,
            })
            .collect(),
        references: (0..REFS)
            .map(|i| ReferenceFact {
                name: name(rng.rank()),
                kind: EdgeKind::Calls,
                range: r(i * 20 + 5),
                enclosing: Some(i % DEFS),
                reach: Reach::Any,
            })
            .collect(),
        error_ranges: Vec::new(),
    }
}

/// Longest single calls, by operation.
#[derive(Default)]
struct Longest(Mutex<Vec<(&'static str, Duration)>>);

impl Longest {
    fn time<T>(&self, op: &'static str, f: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        let out = f();
        let took = start.elapsed();
        let mut all = self.0.lock().unwrap();
        match all.iter_mut().find(|(o, _)| *o == op) {
            Some((_, d)) => *d = (*d).max(took),
            None => all.push((op, took)),
        }
        out
    }
}

struct Run {
    scratch: Scratch,
    longest: Longest,
}

impl Run {
    /// Files `first..first + n` under `dir`; content IDs start at `first`. A file whose
    /// number is a multiple of 20 has no extraction profile, so it is a gap.
    fn files(&self, rng: &mut Rng, dir: &str, first: u32, n: u32, gaps: bool) -> Vec<FileEntry> {
        let entries: Vec<FileEntry> = (first..first + n)
            .map(|i| FileEntry {
                path: path(&format!("{dir}/m{:02}/f{i}", i % 64)),
                content: content(i),
                size: u64::from(i),
                extraction: (!(gaps && i % 20 == 0)).then(|| profile("x")),
            })
            .collect();
        let records: Vec<_> = entries
            .iter()
            .filter_map(|e| e.fact_key())
            .map(|k| (k, facts(rng)))
            .collect();
        for batch in records.chunks(FACTS_BATCH) {
            self.longest.time("put_many", || {
                self.scratch
                    .facts()
                    .put_many(&cx(), batch.to_vec())
                    .unwrap()
            });
        }
        entries
    }

    fn base(&self, key: u8, files: &[FileEntry]) {
        let views = self.scratch.views();
        for batch in files.chunks(BATCH_LIMIT) {
            self.longest.time("extend_base", || {
                views
                    .extend_base(
                        &cx(),
                        base_key(key),
                        &crate::support::listing(),
                        batch.to_vec(),
                    )
                    .unwrap()
            });
        }
        views.seal_base(&cx(), base_key(key)).unwrap();
        self.index(IndexTarget::Base(base_key(key)));
    }

    fn index(&self, target: IndexTarget) {
        let mut after = None;
        loop {
            after = self
                .longest
                .time("index_names", || {
                    self.scratch
                        .views()
                        .index_names(&cx(), target, after)
                        .unwrap()
                })
                .next;
            if after.is_none() {
                return;
            }
        }
    }

    fn publish(&self, workspace: u128, sequence: u64, overlay: Overlay) {
        self.longest.time("publish", || {
            self.scratch
                .views()
                .publish(
                    &cx(),
                    Publication {
                        revision: rev(workspace, sequence),
                        overlay,
                    },
                )
                .unwrap()
        });
        self.index(IndexTarget::Overlay(WorkspaceId(workspace)));
    }
}

fn percentiles(label: &str, mut samples: Vec<Duration>) {
    samples.sort();
    let at = |q: f64| samples[((samples.len() - 1) as f64 * q) as usize];
    println!(
        "  {label:<44} p50 {:>9.3?}  p95 {:>9.3?}  max {:>9.3?}",
        at(0.5),
        at(0.95),
        samples[samples.len() - 1]
    );
}

/// The lookups of the brief, `CALLS` times each, in Y's workspace.
fn measure(run: &Run) {
    let index = run.scratch.index();
    let views = run.scratch.views();
    let r = rev(Y_WORKSPACE, 1);
    let common = name(0);
    let prefix: String = common.to_lowercase().chars().take(2).collect();
    let named: Vec<String> = (0..100).map(name).collect();
    let time = |label: &str, mut f: Box<dyn FnMut() -> usize + '_>| {
        let mut samples = Vec::with_capacity(CALLS);
        let mut results = 0;
        for _ in 0..CALLS {
            let start = Instant::now();
            results = f();
            samples.push(start.elapsed());
        }
        percentiles(&format!("{label} ({results} results)"), samples);
    };
    time(
        "definitions Exact common, limit 100",
        Box::new(|| {
            index
                .definitions(
                    &cx(),
                    r,
                    &NameMatch::Exact(common.clone()),
                    &[],
                    None,
                    None,
                    100,
                )
                .unwrap()
                .hits
                .len()
        }),
    );
    time(
        "definitions Prefix 2 chars, limit 100",
        Box::new(|| {
            index
                .definitions(
                    &cx(),
                    r,
                    &NameMatch::Prefix(prefix.clone()),
                    &[],
                    None,
                    None,
                    100,
                )
                .unwrap()
                .hits
                .len()
        }),
    );
    time(
        "references_to common, limit 100",
        Box::new(|| {
            index
                .references_to(&cx(), r, &common, &[], None, 100)
                .unwrap()
                .hits
                .len()
        }),
    );
    time(
        "definitions_named 100 names x 4",
        Box::new(|| {
            index
                .definitions_named(&cx(), r, &named, 4)
                .unwrap()
                .iter()
                .map(Vec::len)
                .sum()
        }),
    );
    time(
        "entries page of 100",
        Box::new(|| views.entries(&cx(), r, None, None, 100).unwrap().len()),
    );
    time(
        "counts",
        Box::new(|| index.counts(&cx(), r).unwrap().indexed as usize),
    );
    time(
        "gaps page of 100",
        Box::new(|| index.gaps(&cx(), r, None, None, 100).unwrap().len()),
    );
}

#[test]
#[ignore = "minutes of work at the plan's scale; run explicitly with --release"]
fn scale_lookups_in_one_repository_while_another_is_written() {
    let began = Instant::now();
    let run = Arc::new(Run {
        scratch: Scratch::new("scale"),
        longest: Longest::default(),
    });
    let mut rng = Rng(0x2545_f491_4f6c_dd1d);

    // Repository X.
    let x = run.files(&mut rng, "x", 0, X_FILES, false);
    println!("X facts stored at {:.1?}", began.elapsed());
    run.base(1, &x);
    println!("X base sealed and posted at {:.1?}", began.elapsed());
    for w in 1..=WORKSPACES {
        register(&run.scratch, w, None);
        let first = 1_000_000 + u32::try_from(w).unwrap() * OVERLAY;
        let changes = run
            .files(&mut rng, "x", first, OVERLAY, false)
            .into_iter()
            .zip(&x[(w as usize * 1000)..])
            .map(|(mut f, old)| {
                f.path = old.path.clone();
                FileChange::Upsert(f)
            })
            .collect();
        run.publish(
            w,
            1,
            Overlay::Replace {
                base: Some(base_key(1)),
                changes,
            },
        );
    }
    println!("X workspaces published at {:.1?}", began.elapsed());

    // Repository Y.
    let y = run.files(&mut rng, "y", 2_000_000, Y_FILES, true);
    run.base(2, &y);
    register(&run.scratch, Y_WORKSPACE, None);
    let changes = run
        .files(&mut rng, "y", 3_000_000, 30, true)
        .into_iter()
        .zip(y.iter().step_by(97))
        .map(|(mut f, old)| {
            f.path = old.path.clone();
            FileChange::Upsert(f)
        })
        .collect();
    run.publish(
        Y_WORKSPACE,
        1,
        Overlay::Replace {
            base: Some(base_key(2)),
            changes,
        },
    );
    let setup = began.elapsed();
    println!("setup done at {setup:.1?}");

    // What a ranked search reads: every distinct definition name of an X workspace's view,
    // its 50,000-file base and its overlay, page by page.
    let mut samples = Vec::new();
    let mut listed = 0;
    for _ in 0..20 {
        let start = Instant::now();
        let mut after: Option<String> = None;
        listed = 0;
        loop {
            let page = run
                .scratch
                .index()
                .definition_names(&cx(), rev(1, 1), after.as_deref(), PAGE_LIMIT)
                .unwrap();
            listed += page.len();
            let done = page.len() < PAGE_LIMIT as usize;
            after = page.into_iter().last();
            if done {
                break;
            }
        }
        samples.push(start.elapsed());
    }
    percentiles(
        &format!("definition_names of an X view, every page ({listed} names)"),
        samples,
    );

    println!("Y lookups, store otherwise idle:");
    measure(&run);

    // The background writer: amend 300 of X's files in its own workspace, post them, and
    // collect every revision but the latest, until told to stop.
    register(&run.scratch, BACKGROUND, None);
    run.publish(
        BACKGROUND,
        1,
        Overlay::Replace {
            base: Some(base_key(1)),
            changes: Vec::new(),
        },
    );
    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let (run, stop, x) = (run.clone(), stop.clone(), x.clone());
        std::thread::spawn(move || {
            let mut rng = Rng(0x1234_5678_9abc_def1);
            let mut sequence = 1;
            let mut amendments = 0u32;
            while !stop.load(Ordering::SeqCst) {
                let first = 4_000_000 + amendments * OVERLAY;
                // The same 900 paths in turn, so the overlay stays within `BATCH_LIMIT`.
                let offset = (amendments as usize % 3) * OVERLAY as usize;
                let changes = run
                    .files(&mut rng, "x", first, OVERLAY, false)
                    .into_iter()
                    .zip(&x[offset..])
                    .map(|(mut f, old)| {
                        f.path = old.path.clone();
                        FileChange::Upsert(f)
                    })
                    .collect();
                run.publish(
                    BACKGROUND,
                    sequence + 1,
                    Overlay::Amend {
                        from: sequence,
                        changes,
                    },
                );
                sequence += 1;
                while !run.longest.time("collect_revisions", || {
                    run.scratch
                        .views()
                        .collect_revisions(&cx(), WorkspaceId(BACKGROUND), &[], 64)
                        .unwrap()
                }) {}
                amendments += 1;
            }
            amendments
        })
    };
    println!("Y lookups, while X is amended, posted and collected in the background:");
    measure(&run);
    stop.store(true, Ordering::SeqCst);
    let amendments = writer.join().unwrap();
    println!("  (the background writer completed {amendments} amendments of {OVERLAY} files)");

    println!("wall time {:.1?} (setup {setup:.1?})", began.elapsed());
    println!("longest single call:");
    for (op, took) in run.longest.0.lock().unwrap().iter() {
        println!("  {op:<20} {took:.1?}");
    }
    let raw = run.scratch.raw();
    let pages: i64 = raw
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .unwrap();
    let size: i64 = raw.query_row("PRAGMA page_size", [], |r| r.get(0)).unwrap();
    println!(
        "database {:.1} MiB (main file pages; the WAL aside)",
        (pages * size) as f64 / 1048576.0
    );
    let tables: Vec<String> = raw
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    for table in tables {
        let rows: i64 = raw
            .query_row(&format!("SELECT count(*) FROM \"{table}\""), [], |r| {
                r.get(0)
            })
            .unwrap();
        println!("  {table:<20} {rows:>12} rows");
    }
}
