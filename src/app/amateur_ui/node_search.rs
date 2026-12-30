//! Project node name matching, built and queried on one worker at a time.
use crate::amateur::{NodeMatch, SearchResult};
use crate::graph::{models::NodeId, routing::MeshNetwork};
use eframe::egui;
use std::sync::{Arc, mpsc};

pub(super) type Stamp = (u64, u64);

struct IndexedNode {
    id: NodeId,
    name: String,
    shortname: Option<String>,
}

#[derive(Clone)]
pub(super) struct Matches {
    pub(super) ids: Arc<[NodeId]>,
    pub(super) exact: Option<NodeId>,
}

impl Matches {
    pub(super) fn into_results(self, mesh: &MeshNetwork) -> Vec<SearchResult> {
        self.ids
            .iter()
            .filter_map(|&id| {
                let node = mesh.get_node(id)?;
                Some(SearchResult::Node(NodeMatch {
                    id,
                    name: node.name.clone(),
                    shortname: node.shortname.clone(),
                    lat: node.lat,
                    lon: node.lon,
                }))
            })
            .collect()
    }
}

struct Reply {
    stamp: Stamp,
    raw_term: String,
    index: Arc<[IndexedNode]>,
    matches: Matches,
}

#[derive(Default)]
pub(super) struct NodeSearch {
    ready: Option<Reply>,
    worker: Option<mpsc::Receiver<Reply>>,
}

impl NodeSearch {
    pub(super) fn matching(&self, stamp: Stamp, term: &str) -> Option<&Matches> {
        self.ready
            .as_ref()
            .filter(|reply| reply.stamp == stamp && reply.raw_term == term)
            .map(|reply| &reply.matches)
    }

    pub(super) fn update(
        &mut self,
        ctx: &egui::Context,
        mesh: &MeshNetwork,
        stamp: Stamp,
        term: &str,
    ) {
        if let Some(worker) = &self.worker {
            match worker.try_recv() {
                Ok(reply) => {
                    let previous = self.ready.replace(reply);
                    if let Some(retired) = previous
                        && self
                            .ready
                            .as_ref()
                            .is_some_and(|current| retired.stamp != current.stamp)
                    {
                        rayon::spawn(move || drop(retired));
                    }
                    self.worker = None;
                }
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => self.worker = None,
            }
        }
        if term.is_empty() || self.matching(stamp, term).is_some() {
            return;
        }
        let cached_index = self
            .ready
            .as_ref()
            .filter(|reply| reply.stamp == stamp)
            .map(|reply| reply.index.clone());
        let source = cached_index.is_none().then(|| mesh.node_list_source());
        let raw_term = term.to_owned();
        let (tx, rx) = mpsc::channel();
        self.worker = Some(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let index = cached_index.unwrap_or_else(|| {
                source
                    .expect("cache miss captures a node list")
                    .into_mesh()
                    .nodes()
                    .map(|node| IndexedNode {
                        id: node.id,
                        name: node.name.to_lowercase(),
                        shortname: node.shortname.as_deref().map(str::to_lowercase),
                    })
                    .collect()
            });
            let term = raw_term.to_lowercase();
            let matches = match_names(&index, &term);
            let _ = tx.send(Reply {
                stamp,
                raw_term,
                index,
                matches,
            });
            ctx.request_repaint();
        });
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum MatchQuality {
    Exact,
    Prefix,
    Contains,
}

fn match_names(index: &[IndexedNode], term: &str) -> Matches {
    let quality = |name: &str| {
        if name == term {
            Some(MatchQuality::Exact)
        } else if name.starts_with(term) {
            Some(MatchQuality::Prefix)
        } else if name.contains(term) {
            Some(MatchQuality::Contains)
        } else {
            None
        }
    };
    let mut ranked = index
        .iter()
        .filter_map(|node| {
            let best = quality(&node.name)
                .into_iter()
                .chain(node.shortname.as_deref().and_then(quality))
                .min()?;
            Some((best, node.id))
        })
        .collect::<Vec<_>>();
    ranked.sort_by_key(|&(quality, _)| quality);
    let exact = match ranked.as_slice() {
        [(MatchQuality::Exact, id)] => Some(*id),
        [(MatchQuality::Exact, id), (second, _), ..] if *second != MatchQuality::Exact => Some(*id),
        _ => None,
    };
    Matches {
        ids: ranked.into_iter().map(|(_, id)| id).collect(),
        exact,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matching_keeps_every_result_and_ranks_exact_shortname_first() {
        let index = (1..=30)
            .map(|id| IndexedNode {
                id,
                name: format!("north relay {id}"),
                shortname: (id == 17).then(|| "north".to_owned()),
            })
            .collect::<Vec<_>>();
        let matches = match_names(&index, "north");
        assert_eq!(matches.ids.len(), 30);
        assert_eq!(matches.exact, Some(17));
        assert_eq!(matches.ids[0], 17);
        assert_eq!(match_names(&index, "relay 13").ids.as_ref(), &[13]);
    }

    #[test]
    fn matching_prioritizes_prefixes_and_keeps_duplicate_exact_matches_ambiguous() {
        let index = [
            IndexedNode {
                id: 1,
                name: "old larch".into(),
                shortname: None,
            },
            IndexedNode {
                id: 2,
                name: "larch ridge".into(),
                shortname: None,
            },
            IndexedNode {
                id: 3,
                name: "larch".into(),
                shortname: None,
            },
            IndexedNode {
                id: 4,
                name: "relay".into(),
                shortname: Some("larch".into()),
            },
        ];
        let matches = match_names(&index, "larch");
        assert_eq!(matches.ids.as_ref(), &[3, 4, 2, 1]);
        assert_eq!(matches.exact, None);
    }
}
