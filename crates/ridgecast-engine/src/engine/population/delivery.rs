use super::{PopulationManager, PopulationTile, PopulationTileEntry};
use crate::engine::geodata_sources::{
    PopulationSource, PopulationSourceLayout, default_population_sources, is_transport_secure,
};
use crate::engine::source_health::{Attempt, Outcome, Source, http_outcome, weighted_order};
use crate::engine::terrain::RasterBounds;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// Constructs the population raster URL for a given base URL and ISO3 code.
/// Supports uppercase country directories and flat mirror layouts. All sources
/// must serve the UN-adjusted constrained variant.
pub fn build_worldpop_url(base_url: &str, iso3_upper: &str, iso3_lower: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.contains("releases/download") || base.ends_with("/flat") {
        format!("{}/{}_ppp_2020_UNadj_constrained.tif", base, iso3_lower)
    } else {
        format!(
            "{}/{}/{}_ppp_2020_UNadj_constrained.tif",
            base, iso3_upper, iso3_lower
        )
    }
}

pub(super) fn build_flat_worldpop_url(base_url: &str, iso3_lower: &str) -> String {
    format!(
        "{}/{}_ppp_2020_UNadj_constrained.tif",
        base_url.trim_end_matches('/'),
        iso3_lower
    )
}

fn github_archive_stem(iso3_lower: &str) -> String {
    format!("{}_ppp_2020_UNadj_constrained", iso3_lower)
}

pub(crate) fn build_github_archive_part_url(base_url: &str, iso3_lower: &str, part: u16) -> String {
    format!(
        "{}/{}.7z.{part:03}",
        base_url.trim_end_matches('/'),
        github_archive_stem(iso3_lower)
    )
}

pub(crate) fn population_source_tiff_url(
    source: &PopulationSource,
    iso3_upper: &str,
    iso3_lower: &str,
) -> String {
    match source.layout {
        PopulationSourceLayout::FlatTiff | PopulationSourceLayout::GitHubRelease => {
            build_flat_worldpop_url(&source.base_url, iso3_lower)
        }
        PopulationSourceLayout::WorldPopDirectory => {
            build_worldpop_url(&source.base_url, iso3_upper, iso3_lower)
        }
        PopulationSourceLayout::SourceCooperativeDirectory => format!(
            "{}/{}/{}_ppp_2020_UNadj_constrained.tif",
            source.base_url.trim_end_matches('/'),
            iso3_lower,
            iso3_lower
        ),
    }
}

/// Whether a configured population endpoint will be attempted.
///
/// The HTTPS requirement matters more here than for the raster mirrors: the
/// GitHub layout hands the response to a 7-Zip extractor, so a plaintext
/// endpoint lets an on-path attacker choose the bytes that
/// [`extract_population_archive`] unpacks.
fn source_is_usable(source: &PopulationSource) -> bool {
    if !source.enabled || source.base_url.trim().is_empty() {
        return false;
    }
    if !is_transport_secure(&source.base_url) {
        eprintln!(
            "[Population] Skipping {:?}: only https:// endpoints are used",
            source.label
        );
        return false;
    }
    true
}

const POPULATION_DATASET: &str = "WorldPop 2020 constrained population";

#[derive(Clone)]
pub(super) struct PopulationDelivery {
    config: PopulationSource,
    pub(super) url: String,
    health: Source,
    verified_equivalent: bool,
}

pub(super) fn valid_candidate(path: &Path, country: &str) -> bool {
    PopulationManager::load_tile_from_disk(path, country, "staging").is_some_and(|tile| {
        super::countries::intersects_country(country, &tile) && tile.chunk_data(0).is_some()
    })
}

impl PopulationManager {
    pub(crate) fn download_routes(&self) -> Vec<Source> {
        self.sources
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .download_sources
            .iter()
            .filter(|source| source_is_usable(source))
            .map(|source| Source::new(POPULATION_DATASET, &source.base_url))
            .collect()
    }
}

pub(super) fn population_deliveries(
    sources: &[PopulationSource],
    country: (&str, &str),
    partial: &Path,
) -> Vec<PopulationDelivery> {
    let defaults = default_population_sources();
    let mut deliveries: Vec<_> = sources
        .iter()
        .filter(|source| source_is_usable(source))
        .map(|source| {
            let url = population_source_tiff_url(source, country.0, country.1);
            let verified_equivalent = defaults.iter().any(|default| {
                source.base_url.trim_end_matches('/') == default.base_url.trim_end_matches('/')
                    && source.layout == default.layout
                    && source.multipart_7z == default.multipart_7z
            });
            PopulationDelivery {
                config: source.clone(),
                health: Source::new(POPULATION_DATASET, &url),
                url,
                verified_equivalent,
            }
        })
        .collect();
    let partial_url = read_partial_source(partial)
        .and_then(|(url, _)| (partial_bytes_on_disk(partial) > 0).then_some(url));
    for group in deliveries.chunk_by_mut(|a, b| a.verified_equivalent && b.verified_equivalent) {
        if group.len() < 2 {
            continue;
        }
        let choices: Vec<_> = group
            .iter()
            .map(|delivery| delivery.health.clone())
            .collect();
        let mut order = weighted_order(country.1, &choices);
        if let Some(position) = order
            .iter()
            .position(|&index| partial_url.as_ref() == Some(&group[index].url))
        {
            order[..=position].rotate_right(1);
        }
        let preferred: Vec<_> = order
            .into_iter()
            .map(|index| group[index].clone())
            .collect();
        group.clone_from_slice(&preferred);
    }
    deliveries
}

pub(super) enum PopulationDownloadError {
    Canceled,
    Deferred(Duration),
    Missing(String),
    Transport(String),
    Local(String),
    Failed(String),
    /// Failed against a source that ignored `Range` and answered a resume
    /// request with the whole file from byte zero. `data.worldpop.org`
    /// advertises `Accept-Ranges: bytes` and does exactly this. Retrying such a
    /// source re-transfers the same ground instead of converging, so the caller
    /// must move on rather than spend its remaining attempts.
    NotResumable(String),
}

/// One logical population download, carried across every mirror attempt and
/// every multipart archive part.
///
/// `bytes` is the running network total rather than a per-attempt count. The
/// tracker derives its transfer rate from the delta against the last published
/// figure, so restarting the count at zero when a mirror dies partway through
/// would walk the progress bar backwards and stall the rate at 0 B/s until the
/// replacement passed the abandoned mirror's high-water mark. Streaming updates
/// it in place, which keeps the total accurate even on the error paths.
pub(super) struct PopulationTransfer<'a> {
    tile_id: &'a str,
    ticket: crate::engine::download_tracker::DownloadTicket,
    bytes: usize,
}

impl PopulationTransfer<'_> {
    fn send(
        &self,
        request: reqwest::blocking::RequestBuilder,
        source: &Source,
    ) -> Result<(reqwest::blocking::Response, Attempt), PopulationDownloadError> {
        use crate::engine::download_tracker::checkpoint;

        if !checkpoint(self.ticket) {
            return Err(PopulationDownloadError::Canceled);
        }
        let attempt = source.admit().map_err(PopulationDownloadError::Deferred)?;
        let response = request.send();
        if !checkpoint(self.ticket) {
            return Err(PopulationDownloadError::Canceled);
        }
        match response {
            Ok(response) => Ok((response, attempt)),
            Err(error) => {
                attempt.finish(Outcome::Transport);
                Err(PopulationDownloadError::Transport(format!(
                    "HTTP request failed: {}",
                    error.without_url()
                )))
            }
        }
    }
}

fn stream_population_response_to_file(
    response: reqwest::blocking::Response,
    destination: &Path,
    transfer: &mut PopulationTransfer<'_>,
) -> Result<(), PopulationDownloadError> {
    stream_population_response_into(response, destination, transfer, false)
}

/// Streams a response body to `destination`, appending to an existing partial
/// when `append` is set.
///
/// `transfer.bytes` stays a count of bytes pulled over the network, so a
/// resumed transfer does not credit itself with the bytes an earlier attempt
/// already wrote. The tracker therefore reports the rate of the work actually
/// in progress rather than a spike at the moment a resume starts.
fn stream_population_response_into(
    mut response: reqwest::blocking::Response,
    destination: &Path,
    transfer: &mut PopulationTransfer<'_>,
    append: bool,
) -> Result<(), PopulationDownloadError> {
    use std::io::{Read, Write};

    if let Some(total) = response.content_length().map(|length| length as usize) {
        crate::engine::download_tracker::update_download_total_bytes(
            transfer.tile_id,
            transfer.bytes.saturating_add(total),
        );
    }

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .append(append)
        .truncate(!append)
        .open(destination)
        .map_err(|error| {
            PopulationDownloadError::Local(format!("failed to open temporary file: {error}"))
        })?;
    let mut buffer = vec![0u8; 256 * 1024];
    let mut reporter =
        crate::engine::download_tracker::ProgressReporter::new(transfer.ticket, transfer.tile_id);

    loop {
        match response.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                file.write_all(&buffer[..read]).map_err(|error| {
                    PopulationDownloadError::Local(format!(
                        "failed to write temporary file: {error}"
                    ))
                })?;
                transfer.bytes = transfer.bytes.saturating_add(read);
                if !reporter.tick(transfer.bytes) {
                    return Err(PopulationDownloadError::Canceled);
                }
            }
            Err(error) => {
                return Err(PopulationDownloadError::Transport(format!(
                    "failed while reading response: {error}"
                )));
            }
        }
    }

    if !crate::engine::download_tracker::checkpoint(transfer.ticket) {
        return Err(PopulationDownloadError::Canceled);
    }
    reporter.finish(transfer.bytes);
    Ok(())
}

/// Sidecar recording which URL a `.tmp` partial belongs to and how long the
/// finished file should be.
///
/// Without it a partial is unusable: the fallback chain walks several mirrors,
/// every one of them serves a different byte stream for the same country, and
/// resuming mirror B from the offset mirror A reached would splice two files
/// into a raster that decodes to nonsense. The sidecar makes a partial
/// resumable only against the exact URL that produced it, and anything else
/// starts from zero.
pub(super) fn partial_source_path(temporary_path: &Path) -> PathBuf {
    let mut name = temporary_path.as_os_str().to_os_string();
    name.push(".source");
    PathBuf::from(name)
}

/// Records the sidecar as `<url>\n<total>\n`, with an empty second line when
/// the server did not say how long the finished file is.
pub(super) fn write_partial_source(temporary_path: &Path, url: &str, expected_total: Option<u64>) {
    let total = expected_total.map_or_else(String::new, |bytes| bytes.to_string());
    let _ = std::fs::write(
        partial_source_path(temporary_path),
        format!("{url}\n{total}\n"),
    );
}

/// Parses the sidecar written by `write_partial_source`; `None` if missing or unreadable.
pub(super) fn read_partial_source(temporary_path: &Path) -> Option<(String, Option<u64>)> {
    let content = std::fs::read_to_string(partial_source_path(temporary_path)).ok()?;
    let mut lines = content.lines();
    let url = lines.next()?.to_string();
    let total = lines
        .next()
        .and_then(|line| line.trim().parse::<u64>().ok());
    Some((url, total))
}

/// Size of a `.tmp` partial, or zero when there is none.
fn partial_bytes_on_disk(temporary_path: &Path) -> u64 {
    std::fs::metadata(temporary_path)
        .map(|metadata| metadata.len())
        .unwrap_or_default()
}

/// Deletes a partial and its sidecar, ignoring errors (a leftover is re-validated next time).
pub(super) fn discard_partial(temporary_path: &Path) {
    let _ = std::fs::remove_file(temporary_path);
    let _ = std::fs::remove_file(partial_source_path(temporary_path));
}

/// Bytes of `temporary_path` that a fresh request for `url` may continue from.
pub(super) fn resumable_partial_bytes(temporary_path: &Path, url: &str) -> u64 {
    let on_disk = partial_bytes_on_disk(temporary_path);
    if on_disk == 0 {
        return 0;
    }
    match read_partial_source(temporary_path) {
        Some((recorded_url, recorded_total)) if recorded_url == url => {
            // A partial that already claims to be longer than the finished
            // file is corrupt, not resumable.
            if recorded_total.is_some_and(|total| on_disk > total) {
                discard_partial(temporary_path);
                0
            } else {
                on_disk
            }
        }
        _ => {
            discard_partial(temporary_path);
            0
        }
    }
}

/// Length of the whole file from a `Content-Range` value such as
/// `bytes 1000-1999/4011468120`.
///
/// `Content-Length` on a 206 counts only the slice that was served, so the
/// completeness check has to read the total from here instead. A server is
/// allowed to write the total as `*` when it does not know it, which yields
/// `None` and leaves the transfer unverified rather than wrongly rejected.
pub(super) fn content_range_total(header: &str) -> Option<u64> {
    header.rsplit('/').next()?.trim().parse::<u64>().ok()
}

/// Total length of the finished file as the response describes it: the
/// `Content-Range` total for a 206, otherwise `Content-Length`.
fn expected_total_from_response(response: &reqwest::blocking::Response) -> Option<u64> {
    if response.status() == reqwest::StatusCode::PARTIAL_CONTENT {
        let header = response
            .headers()
            .get(reqwest::header::CONTENT_RANGE)?
            .to_str()
            .ok()?;
        return content_range_total(header);
    }
    response.content_length()
}

/// Downloads one flat population TIFF, continuing an interrupted transfer when
/// the partial on disk came from this same URL.
///
/// A mirror serving a multi-gigabyte raster slowly outlives any single request
/// ceiling, so each attempt has to keep the ground it gained: the transfer then
/// converges across retries and across restarts instead of returning to zero
/// every time the ceiling trips.
///
/// This depends on the host honouring `Range`. The Cloudflare mirror does.
/// `data.worldpop.org` advertises `Accept-Ranges: bytes` and then ignores the
/// header, which [`PopulationDownloadError::NotResumable`] reports so retries
/// against that source stop rather than restarting from zero; the next source
/// in the fallback chain is tried instead.
fn download_raw_population_tile(
    client: &reqwest::blocking::Client,
    url: &str,
    source: &Source,
    temporary_path: &Path,
    transfer: &mut PopulationTransfer<'_>,
) -> Result<(), PopulationDownloadError> {
    let resume_from = if read_partial_source(temporary_path).is_some_and(|(saved, _)| saved == url)
    {
        resumable_partial_bytes(temporary_path, url)
    } else {
        0
    };

    // An attempt that streamed the whole file but died before the rename has
    // nothing left to fetch; asking for a range past the end would only earn a
    // 416 and throw the completed bytes away.
    if resume_from > 0
        && let Some((_, Some(total))) = read_partial_source(temporary_path)
        && resume_from == total
    {
        return Ok(());
    }

    let mut request = client.get(url);
    if resume_from > 0 {
        request = request.header(reqwest::header::RANGE, format!("bytes={resume_from}-"));
    }
    let (response, attempt) = transfer.send(request, source)?;

    // The partial is out of step with what the server will serve -- it has been
    // replaced, or truncated on the host. Start over rather than splice.
    if response.status() == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
        attempt.finish(http_outcome(response.status(), response.headers()));
        if resume_from > 0 {
            discard_partial(temporary_path);
        }
        return Err(PopulationDownloadError::Failed(
            "server rejected the resume range; the partial download was discarded".to_string(),
        ));
    }
    if !response.status().is_success() {
        let outcome = http_outcome(response.status(), response.headers());
        attempt.finish(outcome);
        let detail = format!("server returned {}", response.status());
        return Err(if outcome == Outcome::Missing {
            PopulationDownloadError::Missing(detail)
        } else {
            PopulationDownloadError::Failed(detail)
        });
    }

    // A host that ignores `Range` answers 200 with the whole body, so the
    // partial has to be overwritten rather than appended to.
    let append = resume_from > 0 && response.status() == reqwest::StatusCode::PARTIAL_CONTENT;
    let server_ignored_range = resume_from > 0 && !append;
    let expected_total = expected_total_from_response(&response);
    if !append {
        discard_partial(temporary_path);
    }
    write_partial_source(temporary_path, url, expected_total);

    let mut outcome = stream_population_response_into(response, temporary_path, transfer, append);

    // A truncated body reads as a clean end of stream, so without this the
    // caller would rename a partial raster into the cache as a finished one.
    let on_disk = partial_bytes_on_disk(temporary_path);
    if outcome.is_ok()
        && let Some(total) = expected_total
        && on_disk < total
    {
        outcome = Err(PopulationDownloadError::Transport(format!(
            "connection ended after {on_disk} of {total} bytes"
        )));
    }

    match &outcome {
        Ok(()) => attempt.finish(Outcome::Success),
        Err(PopulationDownloadError::Transport(_))
            if !server_ignored_range && on_disk > resume_from => {}
        Err(PopulationDownloadError::Transport(_)) => attempt.finish(Outcome::Transport),
        Err(PopulationDownloadError::Local(_)) => attempt.finish(Outcome::LocalError),
        _ => {}
    }

    match outcome {
        Err(PopulationDownloadError::Transport(detail)) if server_ignored_range => {
            Err(PopulationDownloadError::NotResumable(format!(
                "{detail}; this source ignores Range requests, so an interrupted transfer cannot be resumed"
            )))
        }
        other => other,
    }
}

/// Whether a 7-Zip entry name is one we are willing to write to disk.
///
/// An archive is free to name its entries `../../evil` — or, on Windows, an
/// absolute path, which `Path::join` substitutes for the destination
/// wholesale. Either one puts attacker-chosen bytes anywhere the process can
/// write, which on Windows includes the per-user Startup folder. The
/// population mirror this archive comes from is user-configurable and its
/// bytes are not signed, so the archive is untrusted input rather than an
/// implementation detail of our own packer.
///
/// `sevenz_rust2` contains its own entry names (this is the RUSTSEC-2026-0245
/// hole that went unfixed in the abandoned `sevenz-rust`), so this check is
/// defense in depth rather than the only thing standing between a hostile
/// archive and the filesystem. It is kept because it judges the name alone: it
/// never touches the filesystem, so there is no window between the check and
/// the write, and it needs no `canonicalize` on a directory tree the archive is
/// still being unpacked into.
pub(super) fn entry_name_is_contained(name: &str) -> bool {
    use std::path::Component;

    let mut names_something = false;
    for component in Path::new(name).components() {
        match component {
            Component::Normal(_) => names_something = true,
            // `./raster.tif` is how some packers spell a plain relative name.
            // A current-directory hop cannot move the write, so refusing it
            // would fail an honest archive for nothing.
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return false,
        }
    }

    // An entry that resolves to no name at all (`""`, `.`) addresses the
    // destination directory itself rather than a file inside it.
    names_something
}

/// Extracts a downloaded release archive, refusing any entry that would land
/// outside `extract_dir`.
///
/// See [`entry_name_is_contained`] for why the entry names cannot be trusted.
pub(super) fn extract_population_archive(
    archive_path: &Path,
    extract_dir: &Path,
) -> Result<(), String> {
    sevenz_rust2::decompress_file_with_extract_fn(
        archive_path,
        extract_dir,
        |entry, reader, dest| {
            if !entry_name_is_contained(entry.name()) {
                return Err(sevenz_rust2::Error::Io(
                    std::io::Error::other(format!(
                        "archive entry {:?} would be written outside the extraction directory",
                        entry.name()
                    )),
                    "entry_name_is_contained".into(),
                ));
            }
            sevenz_rust2::default_entry_extract_fn(entry, reader, dest)
        },
    )
    .map_err(|error| error.to_string())
}

/// Locates the raster inside an extracted release archive.
///
/// Require the exact constrained filename. Accepting an arbitrary TIFF would
/// allow an old unconstrained archive to be cached as the new dataset.
pub(super) fn locate_extracted_tiff(
    extract_dir: &Path,
    expected: &std::ffi::OsStr,
) -> Option<PathBuf> {
    let exact = extract_dir.join(expected);
    if exact.is_file() {
        return Some(exact);
    }

    None
}

/// Cap on total bytes downloaded across all parts of one GitHub release archive.
const MAX_POPULATION_ARCHIVE_BYTES: usize = 4 * 1024 * 1024 * 1024;

/// Ceiling on a single population request, sized to catch a hung connection
/// rather than to bound the transfer. See the client builder for why.
const POPULATION_REQUEST_CEILING: std::time::Duration = std::time::Duration::from_secs(1800);

/// How many times one source may be resumed while it keeps making progress.
const POPULATION_RESUME_ATTEMPTS: u32 = 12;

/// Downloads a multipart `.7z.NNN` release archive (parts 001.. until the first 404), joins the
/// parts, extracts it, and moves the expected TIFF to `destination`. Parts are not resumed; a
/// failure restarts the archive. Blocking network and disk work: worker threads only. The scratch
/// directory beside `destination` is always removed.
fn download_github_archive_tile(
    client: &reqwest::blocking::Client,
    base_url: &str,
    source: &Source,
    iso3_lower: &str,
    destination: &Path,
    transfer: &mut PopulationTransfer<'_>,
) -> Result<(), PopulationDownloadError> {
    let archive_stem = github_archive_stem(iso3_lower);
    let work_dir = destination.with_file_name(format!(".{}.github", transfer.tile_id));
    let _ = std::fs::remove_dir_all(&work_dir);
    std::fs::create_dir_all(&work_dir).map_err(|error| {
        PopulationDownloadError::Failed(format!("failed to create archive workspace: {error}"))
    })?;

    let result = (|| {
        let mut part_paths = Vec::new();

        for part in 1..=999 {
            let url = build_github_archive_part_url(base_url, iso3_lower, part);
            crate::engine::download_tracker::set_download_uri(transfer.tile_id, url.clone());
            let (response, attempt) = transfer.send(client.get(&url), source)?;

            if response.status() == reqwest::StatusCode::NOT_FOUND {
                attempt.finish(Outcome::Missing);
                if part == 1 {
                    return Err(PopulationDownloadError::Missing(
                        "release archive is not available".to_string(),
                    ));
                }
                break;
            }
            if !response.status().is_success() {
                attempt.finish(http_outcome(response.status(), response.headers()));
                return Err(PopulationDownloadError::Failed(format!(
                    "server returned {} for {url}",
                    response.status()
                )));
            }

            let part_path = work_dir.join(format!("{archive_stem}.7z.{part:03}"));
            let streamed = stream_population_response_to_file(response, &part_path, transfer);
            attempt.finish(match &streamed {
                Ok(()) => Outcome::Success,
                Err(PopulationDownloadError::Transport(_)) => Outcome::Transport,
                Err(PopulationDownloadError::Local(_)) => Outcome::LocalError,
                _ => Outcome::Canceled,
            });
            streamed?;
            part_paths.push(part_path);

            if transfer.bytes > MAX_POPULATION_ARCHIVE_BYTES {
                return Err(PopulationDownloadError::Failed(
                    "downloaded archive exceeded maximum permitted size of 4 GiB".to_string(),
                ));
            }
        }

        let archive_path = work_dir.join(format!("{archive_stem}.7z"));
        let mut archive = std::fs::File::create(&archive_path).map_err(|error| {
            PopulationDownloadError::Failed(format!("failed to reassemble archive: {error}"))
        })?;
        for part_path in part_paths {
            let mut part_file = std::fs::File::open(part_path).map_err(|error| {
                PopulationDownloadError::Failed(format!("failed to read archive part: {error}"))
            })?;
            std::io::copy(&mut part_file, &mut archive).map_err(|error| {
                PopulationDownloadError::Failed(format!("failed to reassemble archive: {error}"))
            })?;
        }

        let extract_dir = work_dir.join("extracted");
        extract_population_archive(&archive_path, &extract_dir).map_err(|error| {
            PopulationDownloadError::Failed(format!("failed to extract GitHub archive: {error}"))
        })?;
        let file_name = destination.file_name().ok_or_else(|| {
            PopulationDownloadError::Failed(
                "population cache destination has no filename".to_string(),
            )
        })?;
        let extracted_tile = locate_extracted_tiff(&extract_dir, file_name).ok_or_else(|| {
            PopulationDownloadError::Failed(
                "GitHub archive did not contain the expected TIFF".to_string(),
            )
        })?;
        if !valid_candidate(&extracted_tile, iso3_lower) {
            return Err(PopulationDownloadError::Failed(
                "Invalid extracted population raster".into(),
            ));
        }
        let _mutation = crate::engine::disk_cache::mutation_guard(destination);
        if std::fs::remove_file(destination).is_ok() {
            crate::engine::disk_cache::note_file_removed(destination);
        }
        std::fs::rename(&extracted_tile, destination).map_err(|error| {
            PopulationDownloadError::Failed(format!("failed to cache extracted TIFF: {error}"))
        })?;
        let bytes = std::fs::metadata(destination)
            .map(|metadata| metadata.len())
            .unwrap_or_default();
        crate::engine::disk_cache::note_file_written(destination, bytes);

        Ok(())
    })();

    let _ = std::fs::remove_dir_all(&work_dir);
    result
}

impl PopulationManager {
    /// Fetch (download if needed) the population tile for the ISO3 country code. Returns the
    /// tile if successful.
    ///
    /// Blocking network and disk work: worker threads only. Concurrent callers for the same
    /// country wait for the one download in flight (the UI thread instead gets `None`
    /// immediately). Failures have a retry delay that `clear_failed` can clear; a canceled download keeps its
    /// partial file so it resumes next time.
    pub fn fetch_tile_for_country(&self, iso3: &str) -> Option<Arc<PopulationTile>> {
        self.fetch_with(iso3, download_raw_population_tile)
    }

    pub(super) fn fetch_with(
        &self,
        iso3: &str,
        mut raw: impl FnMut(
            &reqwest::blocking::Client,
            &str,
            &Source,
            &Path,
            &mut PopulationTransfer<'_>,
        ) -> Result<(), PopulationDownloadError>,
    ) -> Option<Arc<PopulationTile>> {
        let source_snapshot = self
            .sources
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let identity = source_snapshot.identity;
        let iso3_upper = iso3.to_ascii_uppercase();
        let iso3_lower = iso3.to_ascii_lowercase();
        let tile_id = format!("worldpop_{}_2020_UNadj_constrained", iso3_lower);
        let filename = format!("{}_ppp_2020_UNadj_constrained.tif", iso3_lower);

        // 1. Already loaded?
        {
            let tiles = self.loaded_tiles_for_source(identity);
            if let Some(tile) = tiles.iter().find(|t| t.id == tile_id) {
                return Some(tile.clone());
            }
        }

        // 2. Previously failed?
        if self
            .failed_tiles
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .peek(&(identity, tile_id.clone()))
            .is_some_and(|until| *until > Instant::now())
        {
            return None;
        }

        // 3. Deduplicate in-flight downloads
        let is_main = crate::engine::terrain::is_main_thread();
        loop {
            {
                let tiles = self.loaded_tiles_for_source(identity);
                if let Some(tile) = tiles.iter().find(|t| t.id == tile_id) {
                    return Some(tile.clone());
                }
            }
            if self
                .failed_tiles
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .peek(&(identity, tile_id.clone()))
                .is_some_and(|until| *until > Instant::now())
            {
                return None;
            }

            let mut in_flight = self
                .in_flight_downloads
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if in_flight.contains(&tile_id) {
                if is_main {
                    return None;
                }
                drop(in_flight);
                std::thread::sleep(std::time::Duration::from_millis(100));
                continue;
            }
            in_flight.insert(tile_id.clone());
            break;
        }

        let result = (|| -> Option<Arc<PopulationTile>> {
            let path = self.cache_dir.join(&filename);
            let mut missing_equivalents: Vec<Source> = Vec::new();
            let mut validated_equivalent = false;

            if !path.exists() {
                // A wedged socket and a slow one need different bounds.
                // `connect_timeout` drops a mirror that is not answering in
                // seconds, while the ceiling on the transfer itself has to
                // tolerate a multi-gigabyte raster from a slow upstream --
                // WorldPop serves these at tens of KB/s. That ceiling is a
                // guard against a hung connection, not a deadline the download
                // is expected to meet: whatever it interrupts is resumed by the
                // next attempt.
                let client = reqwest::blocking::Client::builder()
                    .connect_timeout(std::time::Duration::from_secs(30))
                    .timeout(POPULATION_REQUEST_CEILING)
                    .build()
                    .ok()?;

                let download_ticket = crate::engine::download_tracker::begin_download()?;
                if !crate::engine::download_tracker::checkpoint(download_ticket) {
                    return None;
                }

                // WorldPop files cover the whole country; approximate bounds
                // as global for tracking purposes.
                let bounds = RasterBounds {
                    west: -180.0,
                    south: -90.0,
                    east: 180.0,
                    north: 90.0,
                };
                let tmp_path = self.cache_dir.join(format!("{}.tmp", filename));
                let deliveries = population_deliveries(
                    &source_snapshot.download_sources,
                    (&iso3_upper, &iso3_lower),
                    &tmp_path,
                );
                let initial_url = deliveries.first().map(|delivery| delivery.url.clone());

                crate::engine::download_tracker::register_download(
                    tile_id.clone(),
                    "Population".to_string(),
                    bounds,
                    "100m".to_string(),
                    None,
                    initial_url,
                );

                let mut transfer = PopulationTransfer {
                    tile_id: &tile_id,
                    ticket: download_ticket,
                    bytes: 0,
                };
                let mut cached = false;
                let mut retry_delay = Duration::from_secs(30);
                let mut deferred = false;
                'sources: for (index, delivery) in deliveries.into_iter().enumerate() {
                    let source = &delivery.config;
                    let source_url = &delivery.url;
                    let source_name = &source.label;
                    let use_multipart_archive = source.layout
                        == PopulationSourceLayout::GitHubRelease
                        && source.multipart_7z;
                    eprintln!("[Population] Trying {source_name}: {source_url}");
                    crate::engine::download_tracker::set_download_uri(&tile_id, source_url.clone());

                    // A source gets several attempts, but only while each one
                    // leaves more of the file on disk than it found. That keeps
                    // a slow upstream converging without letting a source that
                    // returns nothing spin: the first attempt that fails to
                    // advance the partial hands over to the next mirror.
                    for attempt in 1..=POPULATION_RESUME_ATTEMPTS {
                        let bytes_before = read_partial_source(&tmp_path)
                            .filter(|(url, _)| url == source_url)
                            .map_or(0, |_| partial_bytes_on_disk(&tmp_path));
                        let result = if use_multipart_archive {
                            download_github_archive_tile(
                                &client,
                                &source.base_url,
                                &delivery.health,
                                &iso3_lower,
                                &path,
                                &mut transfer,
                            )
                        } else {
                            raw(
                                &client,
                                source_url,
                                &delivery.health,
                                &tmp_path,
                                &mut transfer,
                            )
                        };

                        match result {
                            Ok(()) => {
                                if use_multipart_archive {
                                    // The archive path wrote the cache file
                                    // directly, so a partial an earlier mirror
                                    // left behind is now dead weight -- and it
                                    // can be gigabytes of it.
                                    discard_partial(&tmp_path);
                                } else {
                                    if !valid_candidate(&tmp_path, &iso3_upper) {
                                        discard_partial(&tmp_path);
                                        delivery.health.note("Invalid population raster");
                                        break;
                                    }
                                    let _mutation =
                                        crate::engine::disk_cache::mutation_guard(&path);
                                    if std::fs::remove_file(&path).is_ok() {
                                        crate::engine::disk_cache::note_file_removed(&path);
                                    }
                                    if std::fs::rename(&tmp_path, &path).is_err() {
                                        eprintln!("[Population] Failed to cache downloaded TIFF.");
                                        discard_partial(&tmp_path);
                                        break 'sources;
                                    }
                                    let bytes = std::fs::metadata(&path)
                                        .map(|metadata| metadata.len())
                                        .unwrap_or_default();
                                    crate::engine::disk_cache::note_file_written(&path, bytes);
                                    let _ = std::fs::remove_file(partial_source_path(&tmp_path));
                                }
                                delivery.health.record_download(
                                    &path,
                                    index > 0,
                                    transfer.ticket.generation(),
                                );
                                cached = true;
                                validated_equivalent = delivery.verified_equivalent;
                                break 'sources;
                            }
                            // The partial is deliberately left in place: a
                            // canceled multi-gigabyte transfer resumes rather
                            // than starting over when the user asks again.
                            Err(PopulationDownloadError::Canceled) => {
                                crate::engine::download_tracker::unregister_download(&tile_id);
                                return None;
                            }
                            Err(PopulationDownloadError::Deferred(delay)) => {
                                retry_delay = retry_delay.min(delay);
                                deferred = true;
                                break;
                            }
                            Err(PopulationDownloadError::Missing(error)) => {
                                eprintln!("[Population] {source_name} unavailable: {error}");
                                if delivery.verified_equivalent {
                                    missing_equivalents.push(delivery.health.clone());
                                }
                                break;
                            }
                            Err(PopulationDownloadError::Local(error)) => {
                                eprintln!("[Population] Local cache error: {error}");
                                break 'sources;
                            }
                            Err(
                                PopulationDownloadError::NotResumable(error)
                                | PopulationDownloadError::Failed(error),
                            ) => {
                                eprintln!("[Population] {source_name} unavailable: {error}");
                                break;
                            }
                            Err(PopulationDownloadError::Transport(error)) => {
                                eprintln!("[Population] {source_name} unavailable: {error}");
                                if use_multipart_archive {
                                    break;
                                }
                                let bytes_after = partial_bytes_on_disk(&tmp_path);
                                if bytes_after <= bytes_before {
                                    break;
                                }
                                eprintln!(
                                    "[Population] Resuming {source_name} from {:.1} MB (attempt {} of {}).",
                                    bytes_after as f64 / 1024.0 / 1024.0,
                                    attempt + 1,
                                    POPULATION_RESUME_ATTEMPTS
                                );
                            }
                        }
                    }

                    // The partial is left for the next mirror to discard rather
                    // than cleared here. `resumable_partial_bytes` refuses a
                    // partial whose sidecar names another URL, so correctness
                    // does not depend on clearing it -- and leaving it means
                    // the ground this source gained is still there when a later
                    // run reaches it again.
                }

                if !cached {
                    eprintln!("[Population] No population source could provide {iso3_upper}.");
                    crate::engine::download_tracker::mark_download_failed_with_detail(
                        &tile_id,
                        if deferred {
                            format!(
                                "No population source supplied {iso3_upper}; at least one source is temporarily deferred."
                            )
                        } else {
                            format!("No enabled population source supplied {iso3_upper}.")
                        },
                    );
                    self.failed_tiles
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .put((identity, tile_id.clone()), Instant::now() + retry_delay);
                    return None;
                }

                crate::engine::download_tracker::unregister_download(&tile_id);
                let cached_bytes = std::fs::metadata(&path)
                    .map(|metadata| metadata.len() as usize)
                    .unwrap_or_default();
                eprintln!(
                    "[Population] Downloaded and cached {} ({:.1} MB).",
                    tile_id,
                    cached_bytes as f64 / 1024.0 / 1024.0
                );
            }

            // Decode from disk
            match Self::load_tile_from_disk(&path, &iso3_upper, &tile_id) {
                Some(tile) => {
                    if validated_equivalent {
                        for missing in missing_equivalents {
                            missing.confirm_expected_miss();
                        }
                    }
                    Some(Arc::new(tile))
                }
                None => {
                    let _ = std::fs::remove_file(&path);
                    self.failed_tiles
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .put(
                            (identity, tile_id.clone()),
                            Instant::now() + Duration::from_secs(30),
                        );
                    None
                }
            }
        })();

        if let Some(ref tile) = result {
            let mut tiles = self.tiles.write().unwrap_or_else(|e| e.into_inner());
            if !tiles
                .iter()
                .any(|t| t.source_identity == identity && t.id == tile.id)
            {
                tiles.push(PopulationTileEntry {
                    source_identity: identity,
                    tile: tile.clone(),
                });
                self.data_revision.fetch_add(1, Ordering::Release);
            }
        }

        self.in_flight_downloads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&tile_id);
        result
    }
}
