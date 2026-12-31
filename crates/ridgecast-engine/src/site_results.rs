//! Immutable, chunked Site Finder publications and a bounded latest-value mailbox.
use crate::jobs::SiteFinderResult;
use std::sync::{Arc, Mutex, OnceLock, mpsc};

const CHUNK_SIZE: usize = 4096;

/// Rows are an `Option` only so `Drop` can move the buffer to the disposal thread.
#[derive(Clone, Debug)]
struct Chunk {
    rows: Option<Vec<SiteFinderResult>>,
}

impl Chunk {
    fn rows(&self) -> &[SiteFinderResult] {
        self.rows.as_deref().unwrap_or_default()
    }
}

impl Drop for Chunk {
    fn drop(&mut self) {
        // The last reader can be the UI. Retire large buffers on one worker.
        static DISPOSE: OnceLock<mpsc::Sender<Vec<SiteFinderResult>>> = OnceLock::new();
        let sender = DISPOSE.get_or_init(|| {
            let (sender, receiver) = mpsc::channel::<Vec<SiteFinderResult>>();
            std::thread::spawn(move || {
                for rows in receiver {
                    drop(rows);
                }
            });
            sender
        });
        if let Some(rows) = self.rows.take() {
            let _ = sender.send(rows);
        }
    }
}

/// A cheap immutable view: cloning copies chunk handles, never candidate rows.
///
/// Mutation is copy-on-write per chunk (`Arc::make_mut`), so a snapshot held by the UI or a
/// worker is never changed under it.
#[derive(Clone, Debug, Default)]
pub struct SiteResults {
    chunks: Vec<Arc<Chunk>>,
    /// First global index of each chunk; parallel to `chunks`, used for binary search.
    starts: Vec<usize>,
    len: usize,
    /// Cluster-suppression settings already applied to each tier, keyed by the bits of
    /// `resolution_m`. Any edit that could change scores or membership of a tier drops its entry.
    suppression: std::collections::HashMap<u64, crate::site_export::SiteScoreDisplay>,
}

impl SiteResults {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn iter(&self) -> ResultsIter<'_> {
        ResultsIter {
            chunks: &self.chunks,
            front_chunk: 0,
            front_offset: 0,
            back_chunk: self.chunks.len(),
            back_offset: self.chunks.last().map_or(0, |chunk| chunk.rows().len()),
            remaining: self.len,
        }
    }

    pub fn get(&self, index: usize) -> Option<&SiteFinderResult> {
        if index >= self.len {
            return None;
        }
        let chunk = self.starts.partition_point(|start| *start <= index) - 1;
        self.chunks[chunk].rows().get(index - self.starts[chunk])
    }

    pub fn to_vec(&self) -> Vec<SiteFinderResult> {
        self.iter().cloned().collect()
    }

    /// Clears every tier's suppression record up front because the caller may rewrite any row.
    /// Chunks shared with other snapshots are cloned first.
    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut SiteFinderResult> {
        self.suppression.clear();
        self.chunks.iter_mut().flat_map(|chunk| {
            Arc::make_mut(chunk)
                .rows
                .get_or_insert_with(Vec::new)
                .iter_mut()
        })
    }

    pub fn truncate(&mut self, len: usize) {
        *self = self.prefix(len);
    }
    pub fn clear(&mut self) {
        *self = Self::new();
    }
    pub fn first(&self) -> Option<&SiteFinderResult> {
        self.get(0)
    }
    pub fn extend(&mut self, rows: impl IntoIterator<Item = SiteFinderResult>) {
        let rows: Vec<_> = rows.into_iter().collect();
        self.append(&rows);
    }

    /// Adds rows as new chunks and invalidates suppression for the tiers they belong to. Rows
    /// are copied; existing chunks are shared untouched.
    pub fn append(&mut self, rows: &[SiteFinderResult]) {
        for row in rows {
            self.suppression.remove(&row.resolution_m.to_bits());
        }
        for rows in rows.chunks(CHUNK_SIZE) {
            self.starts.push(self.len);
            self.len += rows.len();
            self.chunks.push(Arc::new(Chunk {
                rows: Some(rows.to_vec()),
            }));
        }
    }

    /// The first `len` rows (clamped). Whole chunks are shared; only a partial boundary chunk
    /// is copied, and suppression records are not carried over from `self` in that case.
    pub fn prefix(&self, len: usize) -> Self {
        let len = len.min(self.len);
        if len == self.len {
            return self.clone();
        }
        let mut result = Self::new();
        for chunk in &self.chunks {
            let remaining = len - result.len;
            if remaining == 0 {
                break;
            }
            if remaining >= chunk.rows().len() {
                result.starts.push(result.len);
                result.len += chunk.rows().len();
                result.chunks.push(chunk.clone());
            } else {
                result.append(&chunk.rows()[..remaining]);
            }
        }
        result
    }

    /// True when `newer` extends `self` by appending: every chunk of `self` is the identical
    /// allocation (pointer equality, not value equality), so a consumer can process only the tail.
    pub fn is_prefix_of(&self, newer: &Self) -> bool {
        self.len <= newer.len
            && self.chunks.len() <= newer.chunks.len()
            && self
                .chunks
                .iter()
                .zip(&newer.chunks)
                .all(|(old, new)| Arc::ptr_eq(old, new))
    }

    pub fn suppression_valid(
        &self,
        resolution_m: f64,
        display: crate::site_export::SiteScoreDisplay,
    ) -> bool {
        self.suppression.get(&resolution_m.to_bits()) == Some(&display)
    }

    /// The single display setting applied to every row's tier, or `None` if any tier is
    /// unsuppressed or the tiers disagree.
    pub fn suppression_display(&self) -> Option<crate::site_export::SiteScoreDisplay> {
        let display = self.suppression.values().next().copied()?;
        self.iter()
            .all(|row| self.suppression_valid(row.resolution_m, display))
            .then_some(display)
    }

    pub fn mark_suppressed(&mut self, display: crate::site_export::SiteScoreDisplay) {
        self.suppression = self
            .iter()
            .map(|row| (row.resolution_m.to_bits(), display))
            .collect();
    }

    pub fn mark_tier_suppressed(
        &mut self,
        resolution_m: f64,
        display: crate::site_export::SiteScoreDisplay,
    ) {
        self.suppression.insert(resolution_m.to_bits(), display);
    }

    /// Overwrites the rows of one resolution tier in place, in order, with `rows`. If `rows` has
    /// fewer entries than the tier, the remainder keeps its old values.
    pub fn update_tier(&mut self, resolution_m: f64, rows: &[SiteFinderResult]) {
        let key = resolution_m.to_bits();
        self.suppression.remove(&key);
        let mut replacements = rows.iter();
        for chunk in &mut self.chunks {
            if chunk
                .rows()
                .iter()
                .any(|row| row.resolution_m.to_bits() == key)
            {
                for row in Arc::make_mut(chunk).rows.as_mut().unwrap() {
                    if row.resolution_m.to_bits() == key
                        && let Some(replacement) = replacements.next()
                    {
                        *row = replacement.clone();
                    }
                }
            }
        }
    }
}

pub struct ResultsIter<'a> {
    chunks: &'a [Arc<Chunk>],
    front_chunk: usize,
    front_offset: usize,
    back_chunk: usize,
    back_offset: usize,
    remaining: usize,
}

impl<'a> Iterator for ResultsIter<'a> {
    type Item = &'a SiteFinderResult;
    fn next(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        while self.front_offset == self.chunks[self.front_chunk].rows().len() {
            self.front_chunk += 1;
            self.front_offset = 0;
        }
        let row = &self.chunks[self.front_chunk].rows()[self.front_offset];
        self.front_offset += 1;
        self.remaining -= 1;
        Some(row)
    }
    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.remaining, Some(self.remaining))
    }
}
impl DoubleEndedIterator for ResultsIter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        if self.remaining == 0 {
            return None;
        }
        while self.back_offset == 0 {
            self.back_chunk -= 1;
            self.back_offset = self.chunks[self.back_chunk - 1].rows().len();
        }
        self.back_offset -= 1;
        self.remaining -= 1;
        Some(&self.chunks[self.back_chunk - 1].rows()[self.back_offset])
    }
}
impl ExactSizeIterator for ResultsIter<'_> {}

impl From<Vec<SiteFinderResult>> for SiteResults {
    fn from(rows: Vec<SiteFinderResult>) -> Self {
        let mut result = Self::new();
        let mut rows = rows.into_iter();
        loop {
            let chunk: Vec<_> = rows.by_ref().take(CHUNK_SIZE).collect();
            if chunk.is_empty() {
                return result;
            }
            result.starts.push(result.len);
            result.len += chunk.len();
            result.chunks.push(Arc::new(Chunk { rows: Some(chunk) }));
        }
    }
}

impl FromIterator<SiteFinderResult> for SiteResults {
    fn from_iter<T: IntoIterator<Item = SiteFinderResult>>(rows: T) -> Self {
        Self::from(rows.into_iter().collect::<Vec<_>>())
    }
}

impl std::ops::Index<usize> for SiteResults {
    type Output = SiteFinderResult;
    fn index(&self, index: usize) -> &Self::Output {
        self.get(index)
            .expect("Site Finder result index out of bounds")
    }
}

impl std::ops::IndexMut<usize> for SiteResults {
    fn index_mut(&mut self, index: usize) -> &mut Self::Output {
        self.suppression.clear();
        assert!(index < self.len, "Site Finder result index out of bounds");
        let chunk = self.starts.partition_point(|start| *start <= index) - 1;
        &mut Arc::make_mut(&mut self.chunks[chunk])
            .rows
            .as_mut()
            .unwrap()[index - self.starts[chunk]]
    }
}

impl<'a> IntoIterator for &'a SiteResults {
    type Item = &'a SiteFinderResult;
    type IntoIter = Box<dyn Iterator<Item = Self::Item> + 'a>;
    fn into_iter(self) -> Self::IntoIter {
        Box::new(self.iter())
    }
}

impl serde::Serialize for SiteResults {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut sequence = serializer.serialize_seq(Some(self.len))?;
        for row in self.iter() {
            sequence.serialize_element(row)?;
        }
        sequence.end()
    }
}

impl<'de> serde::Deserialize<'de> for SiteResults {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Vec::<SiteFinderResult>::deserialize(deserializer).map(Self::from)
    }
}

/// Shared state contains at most one pending update, including the final one.
struct Mailbox<T> {
    value: Mutex<Option<T>>,
}

pub struct LatestSender<T>(Arc<Mailbox<T>>);
pub struct LatestReceiver<T>(Arc<Mailbox<T>>);

pub fn latest_channel<T>() -> (LatestSender<T>, LatestReceiver<T>) {
    let shared = Arc::new(Mailbox {
        value: Mutex::new(None),
    });
    (LatestSender(shared.clone()), LatestReceiver(shared))
}

impl<T> Clone for LatestSender<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> LatestSender<T> {
    pub fn send(&self, value: T) {
        let old = self
            .0
            .value
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .replace(value);
        drop(old);
    }
    /// Replaces the pending value with `value`, letting `merge(new, old)` carry over fields the
    /// new value lacks. The old value is dropped outside the lock so a large drop never blocks
    /// the receiver.
    fn send_merged(&self, mut value: T, merge: impl FnOnce(&mut T, &mut T)) {
        let old = {
            let mut slot = self
                .0
                .value
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let mut old = slot.take();
            if let Some(old) = &mut old {
                merge(&mut value, old);
            }
            *slot = Some(value);
            old
        };
        drop(old);
    }
}

impl<T> LatestReceiver<T> {
    pub fn try_recv(&self) -> Result<T, mpsc::TryRecvError> {
        self.0
            .value
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
            .ok_or(mpsc::TryRecvError::Empty)
    }
}

/// Desktop coalesces progress; headless callers retain their streaming channel.
#[derive(Clone)]
pub enum SiteUpdateSender {
    Latest(LatestSender<crate::jobs::SiteFinderUpdate>),
    Stream(mpsc::Sender<crate::jobs::SiteFinderUpdate>),
}

impl SiteUpdateSender {
    /// On the coalescing path, an update that omits `assumptions` or `phase` inherits them from
    /// the replaced one, so dropping intermediate progress never loses them. A finished update
    /// without a phase keeps the old phase only when it was still `Evaluating`.
    pub fn send(&self, update: crate::jobs::SiteFinderUpdate) {
        match self {
            Self::Latest(sender) => sender.send_merged(update, |new, old| {
                if new.assumptions.is_none() {
                    new.assumptions = old.assumptions.take();
                }
                if new.phase.is_none()
                    && (!new.is_finished
                        || matches!(old.phase, Some(crate::jobs::SiteFinderPhase::Evaluating(_))))
                {
                    new.phase = old.phase.take();
                }
            }),
            Self::Stream(sender) => {
                let _ = sender.send(update);
            }
        }
    }
}

impl From<LatestSender<crate::jobs::SiteFinderUpdate>> for SiteUpdateSender {
    fn from(sender: LatestSender<crate::jobs::SiteFinderUpdate>) -> Self {
        Self::Latest(sender)
    }
}
impl From<mpsc::Sender<crate::jobs::SiteFinderUpdate>> for SiteUpdateSender {
    fn from(sender: mpsc::Sender<crate::jobs::SiteFinderUpdate>) -> Self {
        Self::Stream(sender)
    }
}

/// Slice-compatible read access for workers using either chunks or raw vectors.
pub trait SiteResultSource {
    fn len(&self) -> usize;
    fn iter(&self) -> impl DoubleEndedIterator<Item = &SiteFinderResult> + ExactSizeIterator;
    fn get(&self, index: usize) -> Option<&SiteFinderResult>;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn to_vec(&self) -> Vec<SiteFinderResult> {
        self.iter().cloned().collect()
    }
}

impl SiteResultSource for SiteResults {
    fn len(&self) -> usize {
        self.len()
    }
    fn iter(&self) -> impl DoubleEndedIterator<Item = &SiteFinderResult> + ExactSizeIterator {
        self.iter()
    }
    fn get(&self, index: usize) -> Option<&SiteFinderResult> {
        self.get(index)
    }
}
impl SiteResultSource for [SiteFinderResult] {
    fn len(&self) -> usize {
        self.len()
    }
    fn iter(&self) -> impl DoubleEndedIterator<Item = &SiteFinderResult> + ExactSizeIterator {
        self.iter()
    }
    fn get(&self, index: usize) -> Option<&SiteFinderResult> {
        self.get(index)
    }
}
impl SiteResultSource for Vec<SiteFinderResult> {
    fn len(&self) -> usize {
        self.len()
    }
    fn iter(&self) -> impl DoubleEndedIterator<Item = &SiteFinderResult> + ExactSizeIterator {
        <[SiteFinderResult]>::iter(self)
    }
    fn get(&self, index: usize) -> Option<&SiteFinderResult> {
        <[SiteFinderResult]>::get(self, index)
    }
}
impl<const N: usize> SiteResultSource for [SiteFinderResult; N] {
    fn len(&self) -> usize {
        N
    }
    fn iter(&self) -> impl DoubleEndedIterator<Item = &SiteFinderResult> + ExactSizeIterator {
        self.as_slice().iter()
    }
    fn get(&self, index: usize) -> Option<&SiteFinderResult> {
        self.as_slice().get(index)
    }
}
impl<T: SiteResultSource + ?Sized> SiteResultSource for Arc<T> {
    fn len(&self) -> usize {
        (**self).len()
    }
    fn iter(&self) -> impl DoubleEndedIterator<Item = &SiteFinderResult> + ExactSizeIterator {
        (**self).iter()
    }
    fn get(&self, index: usize) -> Option<&SiteFinderResult> {
        (**self).get(index)
    }
}
