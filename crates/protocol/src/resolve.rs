//! What resolves a graph answer's inferred items: the compiler-backed operations a client
//! can ask instead, for the languages a provider serves in the workspace.
//!
//! The graph matches references by name, so its edges are candidates and its counts are of
//! candidates. An answer holding any lists, in `resolve_with`, the operations that give the
//! compiler's answer, decided from its items alone and the workspace's providers:
//!
//! - an incoming edge, a change's caller, a fan-in count or an unreferenced symbol: the
//!   references to the symbol (`semantic.references` at its name);
//! - an outgoing edge, a trace's step or a fan-out count: what the reference at each site
//!   names (`semantic.definition` at the site);
//! - an implementation edge either way: `semantic.implementations` at the interface or its
//!   member.
//!
//! A member held from another file (an inferred `contains` edge) points to nothing: no
//! operation answers which type holds it.

use std::collections::{BTreeSet, HashSet};

use crosscut_contracts::analysis::{ChangeImpact, Ranked};
use crosscut_contracts::capability::Operation;
use crosscut_contracts::evidence::{Confidence, Page};
use crosscut_contracts::graph::{Direction, Edge, EdgeKind, EdgeTarget, Neighbors, Symbol, Traces};
use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::scope::WorkspaceId;
use crosscut_contracts::semantic::SemanticQueries;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// A compiler-backed operation that resolves what a graph answer matched by name.
#[derive(
    Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize, JsonSchema,
)]
pub enum WireResolver {
    /// `semantic.references` at a symbol's name: the references to it.
    #[serde(rename = "semantic.references")]
    References,
    /// `semantic.definition` at an edge's site: what the reference there names.
    #[serde(rename = "semantic.definition")]
    Definition,
    /// `semantic.implementations` at an interface's or its member's name.
    #[serde(rename = "semantic.implementations")]
    Implementations,
}

impl WireResolver {
    fn operation(self) -> Operation {
        match self {
            WireResolver::References => Operation::References,
            WireResolver::Definition => Operation::Definition,
            WireResolver::Implementations => Operation::Implementations,
        }
    }
}

/// The resolvers `needs` name that `semantic` can answer in `workspace`, in order, each once.
pub(crate) fn resolve_with<'a>(
    semantic: &dyn SemanticQueries,
    workspace: WorkspaceId,
    needs: impl IntoIterator<Item = (WireResolver, &'a LanguageId)>,
) -> Vec<WireResolver> {
    let mut asked = HashSet::new();
    let mut found = BTreeSet::new();
    for (resolver, language) in needs {
        if found.contains(&resolver) || !asked.insert((resolver, language)) {
            continue;
        }
        if semantic.compiler_backed(workspace, language, resolver.operation()) {
            found.insert(resolver);
        }
    }
    found.into_iter().collect()
}

/// What resolves one inferred edge, seen as `incoming` to the symbol asked about or as
/// going out from it.
fn edge_need(edge: &Edge, incoming: bool) -> Option<(WireResolver, &LanguageId)> {
    if edge.confidence != Confidence::Inferred || edge.kind == EdgeKind::Contains {
        return None;
    }
    let to = match &edge.to {
        EdgeTarget::Symbol(symbol) => Some(&symbol.language),
        EdgeTarget::Unresolved(_) => None,
    };
    let from = edge.from.as_ref().map(|symbol| &symbol.language);
    Some(match (edge.kind, incoming) {
        (EdgeKind::Implements, _) => (WireResolver::Implementations, to.or(from)?),
        (_, true) => (WireResolver::References, to.or(from)?),
        (_, false) => (WireResolver::Definition, from.or(to)?),
    })
}

pub(crate) fn neighbors(
    neighbors: &Neighbors,
    direction: Direction,
) -> impl Iterator<Item = (WireResolver, &LanguageId)> {
    let incoming = direction == Direction::Incoming;
    neighbors
        .answers
        .iter()
        .flat_map(|answer| answer.edges.items.iter())
        .filter_map(move |edge| edge_need(edge, incoming))
}

pub(crate) fn traces(traces: &Traces) -> impl Iterator<Item = (WireResolver, &LanguageId)> {
    traces
        .answers
        .iter()
        .flat_map(|pair| pair.paths.iter().flatten())
        .filter_map(|edge| edge_need(edge, false))
}

pub(crate) fn change_impact(
    impact: &ChangeImpact,
) -> impl Iterator<Item = (WireResolver, &LanguageId)> {
    impact
        .callers
        .iter()
        .filter_map(|caller| edge_need(&caller.edge, true))
}

pub(crate) fn fan(ranked: &[Ranked]) -> impl Iterator<Item = (WireResolver, &LanguageId)> {
    ranked
        .iter()
        .flat_map(|ranked| {
            let language = &ranked.symbol.language;
            [
                (ranked.fan_in > 0).then_some((WireResolver::References, language)),
                (ranked.fan_out > 0).then_some((WireResolver::Definition, language)),
            ]
        })
        .flatten()
}

pub(crate) fn unreferenced(
    page: &Page<Symbol>,
) -> impl Iterator<Item = (WireResolver, &LanguageId)> {
    page.items
        .iter()
        .map(|symbol| (WireResolver::References, &symbol.language))
}
