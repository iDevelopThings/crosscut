//! The store tables beside the registry's: extraction facts, file maps, name postings and the
//! stat cache. Version 1 of the schema is the registry tables followed by these.
//!
//! # File maps
//!
//! A *map* is a set of files that share postings. There are two kinds in one table, so every
//! statement over files and postings is written once and serves both:
//!
//! - a **base** map, keyed by its [`BaseMapKey`](crosscut_contracts::store::BaseMapKey),
//!   whose entries are immutable once added, and
//! - the **overlay** map of one workspace, whose entries are versioned by revision sequence.
//!
//! An entry is one file of a map. In a base, `added_seq` is 0 and `removed_seq` is
//! [`CURRENT`]. In an overlay, an entry is in the overlay of revision `s` when
//! `added_seq <= s < removed_seq`. Publishing a change to a path closes the path's current
//! entry (`removed_seq = s`) and adds a new one (`added_seq = s`), so a revision costs one or
//! two rows per changed file, not a copy of the overlay. A `tombstone` entry says the overlay
//! removes a file the base has.
//!
//! The view of revision `s` of a workspace is its base's entries, with each path the overlay
//! holds at `s` replaced or removed. Every read merges the two by path: a base row is dropped
//! when the overlay holds its path at `s`, which is one seek on `(map, path, added_seq)` for
//! the path's newest entry added at or before `s`. The versions of one path never overlap,
//! so that entry is the only one that can hold `s`.
//!
//! `entries_closed` lists the overlay entries a later revision closed (`removed_seq` below
//! [`CURRENT`]), oldest closing first, with when each was added, so collecting the history
//! no retained revision holds is a range seek per pair of retained revisions that never
//! reads the current overlay or a base, and skips in the index the entries the older of the
//! pair still holds.
//!
//! `maps.last_sequence` is, for an overlay map, the highest sequence ever published to it. It
//! outlives the revisions and entries themselves: `forget_workspace` empties the overlay
//! map but leaves its row, so a workspace revived at any point before its record is pruned
//! must publish above every sequence it ever used, as the contract requires; before the
//! entries are gone a reused sequence would also collide with them. It is `NULL` for a
//! base, and for an overlay before its first revision.
//!
//! `maps.tree` and `maps.conversion` are a base's origin
//! ([`BaseOrigin`](crosscut_contracts::store::BaseOrigin)): the Git tree whose checkout
//! writes every file it holds, if one does, and the conversion settings hash. Both are `NULL`
//! for an overlay.
//!
//! `bases_deleting` lists the base being collected, so the next collection call finds it
//! with one seek.
//!
//! # Postings
//!
//! `defs` and `refs` hold one row per definition and reference of a posted entry, where
//! `file` is the entry's ID. `refs` is keyed by `(map, name, file, idx)`; `defs` by
//! `(map, fold, name, file, idx)`, where `fold` is the name lower-cased in Rust (never by
//! SQL, whose `lower` is ASCII only). A prefix lookup without regard to case is one range
//! of the fold; an exact lookup is one (fold, name), so it reads no name that differs only
//! by case. Either is one range seek per map, in key order, with no sort, and never touches
//! another map's rows.
//!
//! A `defs` row also holds `containers`, the names of the definitions it is inside, found
//! from the facts when the row is written ([`FileFacts::containers`], which counts a
//! definition held from outside its body), so a hit needs no read to give its qualified
//! name.
//!
//! [`FileFacts::containers`]: crosscut_contracts::graph::FileFacts::containers
//!
//! `base_names` holds each base map's distinct definition names, keyed by `(map, fold,
//! name)`, written with its `defs` rows (`INSERT OR IGNORE`) and deleted with them when the
//! base is collected. It is what ranked search reads instead of every `defs` row: a base is
//! written once and shared, so its names are one row each however many files define them. An
//! overlay has none; its names are read from its `defs`, which hold at most a batch of files'
//! current versions and the superseded ones not yet collected.
//!
//! Postings are derived from the entry's facts, so deleting an entry's postings needs no
//! index by file: decode the facts and delete each row by its primary key. `defs_by_file`
//! exists for one read, the definition a reference occurs in.
//!
//! # Entry state
//!
//! `state` drives two partial indexes, which are the stored lists the contract promises:
//!
//! | state | meaning | `entries_unposted` | `entries_gaps` |
//! |---|---|---|---|
//! | 0 | has a profile, postings not written | yes | yes |
//! | 1 | posted, no unreadable ranges | | |
//! | 2 | posted, facts record unreadable ranges | | yes |
//! | 3 | nothing to post: no profile, a tombstone, or an overlay version closed before it was posted | | only with a profile |
//!
//! An overlay version closed before it was posted is never posted, since `index_names`
//! posts only current files; it stays a gap in the older retained revisions that hold it.
//!
//! # Totals
//!
//! A base map's `files`, `indexed` and `with_errors` are maintained by the statements that
//! add entries and write postings. An overlay map does not use them; a revision's totals are
//! `revisions.files`, fixed when it is published, and its base's `indexed` and `with_errors`
//! corrected by the at most `BATCH_LIMIT` entries the overlay holds.
//!
//! # What refers to what
//!
//! `stats.workspace` references `workspaces (id)` with no cascade, so pruning a workspace
//! that still has stat records fails as a constraint violation. `maps.workspace` cascades,
//! so pruning deletes the workspace's overlay map row; but `revisions.map` and
//! `entries.map` reference `maps (id)` with no cascade, so the prune still fails while the
//! overlay holds a revision or an entry. Maintenance drains both first; what the cascade
//! removes is only the emptied map row that kept `last_sequence`. Postings carry no foreign keys: they are written
//! and deleted only together with the state of their entry, in one transaction.
//!
//! `profiles` interns extraction profiles. It holds a row per plugin, dialect and version
//! combination ever seen, which is a handful, and is never collected.

/// `removed_seq` of an entry that is current. Sequences above it are refused.
pub(crate) const CURRENT: i64 = i64::MAX;

/// `entries.state` and `maps.state` values. See the module documentation.
pub(crate) mod state {
    pub const UNPOSTED: i64 = 0;
    pub const POSTED: i64 = 1;
    pub const POSTED_WITH_ERRORS: i64 = 2;
    pub const NOTHING_TO_POST: i64 = 3;

    pub const BASE_BUILDING: i64 = 0;
    /// A sealed base, and every overlay map.
    pub const SEALED: i64 = 1;
    /// A base being collected. Nothing may be added to it or published against it.
    pub const DELETING: i64 = 2;
}

pub(crate) const STORE_TABLES: &str = "
CREATE TABLE profiles (
    id INTEGER PRIMARY KEY,
    language TEXT NOT NULL,
    dialect TEXT NOT NULL,
    grammar_version TEXT NOT NULL,
    rules_version INTEGER NOT NULL,
    extractor_version INTEGER NOT NULL,
    UNIQUE (language, dialect, grammar_version, rules_version, extractor_version)
) STRICT;

CREATE TABLE facts (
    id INTEGER PRIMARY KEY,
    content BLOB NOT NULL CHECK (length(content) = 32),
    profile INTEGER NOT NULL REFERENCES profiles (id),
    stored_at INTEGER NOT NULL,
    fact_rows INTEGER NOT NULL,
    error_ranges INTEGER NOT NULL,
    body BLOB NOT NULL,
    UNIQUE (content, profile)
) STRICT;

CREATE TABLE maps (
    id INTEGER PRIMARY KEY,
    base_key BLOB UNIQUE CHECK (base_key IS NULL OR length(base_key) = 32),
    workspace BLOB UNIQUE REFERENCES workspaces (id) ON DELETE CASCADE,
    state INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    files INTEGER NOT NULL DEFAULT 0,
    indexed INTEGER NOT NULL DEFAULT 0,
    with_errors INTEGER NOT NULL DEFAULT 0,
    last_sequence INTEGER,
    tree TEXT,
    conversion BLOB CHECK (conversion IS NULL OR length(conversion) = 32),
    CHECK ((base_key IS NULL) <> (workspace IS NULL)),
    CHECK ((base_key IS NULL) = (conversion IS NULL)),
    CHECK (tree IS NULL OR base_key IS NOT NULL)
) STRICT;
CREATE INDEX base_maps_by_created ON maps (created_at, id) WHERE base_key IS NOT NULL;
CREATE INDEX bases_deleting ON maps (state) WHERE state = 2;

CREATE TABLE revisions (
    map INTEGER NOT NULL REFERENCES maps (id),
    sequence INTEGER NOT NULL,
    base INTEGER REFERENCES maps (id),
    files INTEGER NOT NULL,
    overlay_len INTEGER NOT NULL,
    PRIMARY KEY (map, sequence)
) STRICT, WITHOUT ROWID;
CREATE INDEX revisions_by_base ON revisions (base);

CREATE TABLE entries (
    id INTEGER PRIMARY KEY,
    map INTEGER NOT NULL REFERENCES maps (id),
    path TEXT NOT NULL,
    added_seq INTEGER NOT NULL,
    removed_seq INTEGER NOT NULL,
    tombstone INTEGER NOT NULL,
    content BLOB CHECK (content IS NULL OR length(content) = 32),
    size INTEGER NOT NULL,
    profile INTEGER REFERENCES profiles (id),
    state INTEGER NOT NULL,
    UNIQUE (map, path, added_seq),
    CHECK ((tombstone = 1) = (content IS NULL))
) STRICT;
CREATE INDEX entries_unposted ON entries (map, id) WHERE state = 0;
CREATE INDEX entries_gaps ON entries (map, path, added_seq) WHERE state <> 1 AND profile IS NOT NULL;
CREATE INDEX entries_by_content ON entries (content, profile) WHERE content IS NOT NULL;
CREATE INDEX entries_closed ON entries (map, removed_seq, added_seq) WHERE removed_seq < 9223372036854775807;

CREATE TABLE defs (
    map INTEGER NOT NULL,
    fold TEXT NOT NULL,
    file INTEGER NOT NULL,
    idx INTEGER NOT NULL,
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    name_start INTEGER NOT NULL,
    name_end INTEGER NOT NULL,
    body_start INTEGER NOT NULL,
    body_end INTEGER NOT NULL,
    name_line INTEGER NOT NULL,
    body_first_line INTEGER NOT NULL,
    body_last_line INTEGER NOT NULL,
    container INTEGER,
    containers TEXT NOT NULL,
    PRIMARY KEY (map, fold, name, file, idx)
) STRICT, WITHOUT ROWID;
CREATE INDEX defs_by_file ON defs (file, idx);

CREATE TABLE base_names (
    map INTEGER NOT NULL,
    fold TEXT NOT NULL,
    name TEXT NOT NULL,
    PRIMARY KEY (map, fold, name)
) STRICT, WITHOUT ROWID;

CREATE TABLE refs (
    map INTEGER NOT NULL,
    name TEXT NOT NULL,
    file INTEGER NOT NULL,
    idx INTEGER NOT NULL,
    kind TEXT NOT NULL,
    range_start INTEGER NOT NULL,
    range_end INTEGER NOT NULL,
    line INTEGER NOT NULL,
    enclosing INTEGER,
    reach TEXT NOT NULL,
    PRIMARY KEY (map, name, file, idx)
) STRICT, WITHOUT ROWID;

CREATE TABLE stats (
    workspace BLOB NOT NULL REFERENCES workspaces (id),
    path TEXT NOT NULL,
    size INTEGER NOT NULL,
    modified_ticks INTEGER NOT NULL,
    changed_ticks INTEGER NOT NULL,
    taken_ticks INTEGER NOT NULL,
    content BLOB NOT NULL CHECK (length(content) = 32),
    PRIMARY KEY (workspace, path)
) STRICT, WITHOUT ROWID;
";

/// Version 2: what a definition's and a reference's own text says of which definition a name
/// means ([`Signature`](crosscut_contracts::graph::Signature) and
/// [`SiteFacts`](crosscut_contracts::graph::SiteFacts), encoded as in a fact body). `NULL`, as
/// every row of version 1 has, is the default: nothing said, which is what the rules that
/// wrote those rows capture.
pub(crate) const VERSION_2: &str = "
ALTER TABLE defs ADD COLUMN signature BLOB;
ALTER TABLE refs ADD COLUMN site BLOB;
";
