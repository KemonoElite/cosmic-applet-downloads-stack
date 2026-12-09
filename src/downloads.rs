// SPDX-License-Identifier: GPL-3.0-only

//! Reading the Downloads folder. Nothing here touches the UI, so it runs on a blocking thread.

use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use crate::{chromium, thumbnails};

/// Suffixes browsers add while a download is still being written.
/// `.part`: Firefox; `.crdownload`: Chromium-based; `.download`: Epiphany/Safari; `.opdownload`: Opera.
const PARTIAL: [&str; 4] = [".part", ".crdownload", ".download", ".opdownload"];
/// A download that hasn't grown for this long is shown as stalled.
const STALLED_AFTER: Duration = Duration::from_secs(30);
/// Scans closer together than this don't give a usable speed.
const MIN_RATE_INTERVAL: Duration = Duration::from_millis(250);
/// How much a new speed measurement counts against the running one; lower is steadier.
const RATE_SMOOTHING: f64 = 0.3;

/// One item in the stack.
#[derive(Debug, Clone)]
pub struct Entry {
    /// The file on disk; for a download in progress, the partial file.
    pub path: PathBuf,
    /// The file name, or for a download in progress the name it will have.
    pub name: String,
    /// A Chromium download still under its placeholder name (`Unconfirmed 123456.crdownload`),
    /// so `name` says nothing about the file.
    pub unconfirmed: bool,
    /// Freedesktop icon names to try in order: the specific mime icon first, generic last.
    pub icon_names: Vec<String>,
    /// Set while the file is still downloading.
    pub progress: Option<Progress>,
    /// Set for a finished picture that can be previewed.
    pub picture: Option<thumbnails::Stamp>,
}

/// How far along a download in progress is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    /// Bytes written so far.
    pub received: u64,
    /// `None` when the size isn't known: Firefox, current Chromium-based browsers until they're
    /// done, or a server that doesn't send one.
    pub total: Option<u64>,
    /// Bytes per second, once the file has been seen growing; filled in by [`Rates`].
    pub rate: Option<u64>,
    pub state: State,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Active,
    /// Nothing written for a while.
    Stalled,
    /// The browser says the download failed or was paused.
    Interrupted,
}

impl Progress {
    /// A partial file of `received` bytes, last written at `modified`.
    fn partial(received: u64, modified: SystemTime, now: SystemTime) -> Self {
        let idle = now.duration_since(modified).unwrap_or_default();
        Self {
            received,
            total: None,
            rate: None,
            state: if idle > STALLED_AFTER {
                State::Stalled
            } else {
                State::Active
            },
        }
    }

    /// 0.0 to 1.0, when the total is known.
    pub fn fraction(&self) -> Option<f32> {
        let total = self.total?;
        #[expect(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            reason = "a fraction for a progress bar needs no more precision than f32 holds"
        )]
        let fraction = (self.received as f64 / total as f64).clamp(0.0, 1.0) as f32;
        Some(fraction)
    }
}

/// The user's Downloads folder (`XDG_DOWNLOAD_DIR`), or `~/Downloads` when that isn't set.
pub fn dir() -> Option<PathBuf> {
    [
        dirs::download_dir(),
        dirs::home_dir().map(|home| home.join("Downloads")),
    ]
    .into_iter()
    .flatten()
    .find(|path| path.is_dir())
}

/// What's in the Downloads folder.
#[derive(Debug, Clone, Default)]
pub struct Scan {
    /// The most recently modified finished files and folders, newest first.
    pub files: Vec<Entry>,
    /// Downloads still in progress, newest first.
    pub downloading: Vec<Entry>,
}

/// An entry along with what [`scan`] sorts and filters by.
struct Item {
    modified: SystemTime,
    len: u64,
    entry: Entry,
}

/// The `limit` most recently modified finished items in `dir`, and every download in progress.
/// Hidden and temporary files are skipped.
pub fn scan(dir: &Path, limit: usize) -> Scan {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return Scan::default();
    };

    let now = SystemTime::now();
    let mut items: Vec<Item> = read_dir
        .filter_map(Result::ok)
        .filter_map(|dirent| read_item(&dirent, now))
        .collect();
    hide_firefox_placeholders(&mut items);
    items.sort_by_key(|item| Reverse(item.modified));

    let (mut downloading, mut files): (Vec<Entry>, Vec<Entry>) = items
        .into_iter()
        .map(|item| item.entry)
        .partition(|entry| entry.progress.is_some());
    files.truncate(limit);

    add_browser_totals(&mut downloading);
    Scan { files, downloading }
}

/// `None` for hidden files, temporary files and broken symlinks.
fn read_item(dirent: &fs::DirEntry, now: SystemTime) -> Option<Item> {
    let file_name = dirent.file_name().to_string_lossy().into_owned();
    let path = dirent.path();
    let is_temporary = path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("tmp"));
    if file_name.starts_with('.') || is_temporary {
        return None;
    }

    // Follows symlinks, so broken ones are skipped.
    let meta = fs::metadata(&path).ok()?;
    let modified = meta.modified().ok()?;
    let len = meta.len();

    let unconfirmed = is_unconfirmed(&file_name);
    let (name, progress) = match strip_partial(&file_name) {
        Some(final_name) => (
            final_name.to_owned(),
            Some(Progress::partial(len, modified, now)),
        ),
        None => (file_name, None),
    };

    let icon_names = icon_names(Path::new(&name), meta.is_dir());
    let picture = (progress.is_none() && meta.is_file() && thumbnails::supported(&path))
        .then_some(thumbnails::Stamp { len, modified });

    Some(Item {
        modified,
        len,
        entry: Entry {
            path,
            name,
            unconfirmed,
            icon_names,
            progress,
            picture,
        },
    })
}

/// Firefox creates an empty file under the final name next to the `.part`; only the download in
/// progress is kept.
fn hide_firefox_placeholders(items: &mut Vec<Item>) {
    let downloading: HashSet<String> = items
        .iter()
        .filter(|item| item.entry.progress.is_some())
        .map(|item| item.entry.name.clone())
        .collect();
    items.retain(|item| {
        item.entry.progress.is_some() || item.len > 0 || !downloading.contains(&item.entry.name)
    });
}

/// Fills in the expected size, state and real name of the Chromium downloads the browser has
/// recorded.
///
/// Current Chromium-based browsers only record a download once it has finished, so for those
/// nothing is found and the download keeps a counting size and speed instead.
fn add_browser_totals(entries: &mut [Entry]) {
    let has_crdownload = entries.iter().any(|entry| {
        entry.progress.is_some()
            && entry
                .path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("crdownload"))
    });
    if !has_crdownload {
        return;
    }

    let downloads = chromium::unfinished();
    for entry in entries.iter_mut() {
        let Some(progress) = &mut entry.progress else {
            continue;
        };
        let Some(download) = find_download(&downloads, &entry.path) else {
            continue;
        };

        progress.total = download.total;
        if download.interrupted {
            progress.state = State::Interrupted;
        }
        if let Some(name) = download.target_path.file_name() {
            entry.name = name.to_string_lossy().into_owned();
            entry.unconfirmed = false;
            entry.icon_names = icon_names(Path::new(&entry.name), false);
        }
    }
}

/// Download speeds, worked out from how much each partial file grew between scans.
#[derive(Debug, Default)]
pub struct Rates {
    samples: HashMap<PathBuf, Sample>,
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    at: Instant,
    received: u64,
    /// Smoothed bytes per second.
    rate: Option<f64>,
}

impl Sample {
    fn first(received: u64, at: Instant) -> Self {
        Self {
            at,
            received,
            rate: None,
        }
    }

    /// The sample after this one, when the file is `received` bytes long at `at`.
    fn next(self, received: u64, at: Instant) -> Self {
        // The file shrank because the browser started it over.
        let Some(grown) = received.checked_sub(self.received) else {
            return Self::first(received, at);
        };
        let elapsed = at.saturating_duration_since(self.at);
        // Too soon to tell; keep measuring from this sample.
        if elapsed < MIN_RATE_INTERVAL {
            return self;
        }

        #[expect(
            clippy::cast_precision_loss,
            reason = "byte counts far beyond 2^52 aren't downloaded between two scans"
        )]
        let measured = grown as f64 / elapsed.as_secs_f64();
        let rate = self
            .rate
            .map_or(measured, |rate| rate + RATE_SMOOTHING * (measured - rate));
        Self {
            at,
            received,
            rate: Some(rate),
        }
    }
}

impl Rates {
    /// Sets the `rate` of each download in `entries` from the previous scan, and forgets the
    /// downloads that are gone.
    pub fn update(&mut self, entries: &mut [Entry], now: Instant) {
        let mut samples = HashMap::with_capacity(entries.len());
        for entry in entries.iter_mut() {
            let Some(progress) = &mut entry.progress else {
                continue;
            };
            let sample = self.samples.get(&entry.path).map_or_else(
                || Sample::first(progress.received, now),
                |prev| prev.next(progress.received, now),
            );

            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "the rate is finite and never negative, since files are only measured while they grow"
            )]
            let rate = sample
                .rate
                .filter(|_| progress.state == State::Active)
                .map(|rate| rate.round() as u64)
                .filter(|&rate| rate > 0);
            progress.rate = rate;

            samples.insert(entry.path.clone(), sample);
        }
        self.samples = samples;
    }

    /// Starts over, so a speed isn't averaged across the time the stack was closed.
    pub fn clear(&mut self) {
        self.samples.clear();
    }
}

/// Whether `file_name` is the placeholder Chromium writes to before it settles on a name:
/// `Unconfirmed 123456.crdownload`.
fn is_unconfirmed(file_name: &str) -> bool {
    file_name
        .strip_suffix(".crdownload")
        .and_then(|stem| stem.strip_prefix("Unconfirmed "))
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
}

/// The browser's record for the partial file at `path`. The browser may have stored the real path
/// of a symlinked Downloads folder, so resolved paths are compared too, then the file name alone
/// when it's unambiguous.
fn find_download<'a>(
    downloads: &'a HashMap<PathBuf, chromium::Download>,
    path: &Path,
) -> Option<&'a chromium::Download> {
    if let Some(download) = downloads.get(path) {
        return Some(download);
    }
    if let Ok(real) = fs::canonicalize(path)
        && let Some(download) = downloads.get(&real)
    {
        return Some(download);
    }

    let name = path.file_name()?;
    let mut by_name = downloads
        .values()
        .filter(|download| download.current_path.file_name() == Some(name));
    match (by_name.next(), by_name.next()) {
        (Some(download), None) => Some(download),
        _ => None,
    }
}

/// The name a partial download will have once it's done, if `name` is one.
fn strip_partial(name: &str) -> Option<&str> {
    let lower = name.to_lowercase();
    PARTIAL.iter().find_map(|suffix| {
        lower
            .ends_with(suffix)
            .then(|| &name[..name.len() - suffix.len()])
            .filter(|stem| !stem.is_empty())
    })
}

fn icon_names(path: &Path, is_dir: bool) -> Vec<String> {
    if is_dir {
        return vec!["folder".into()];
    }
    let mut names = Vec::new();
    if let Some(mime) = mime_guess::from_path(path).first() {
        names.push(mime.essence_str().replace('/', "-"));
        names.push(format!("{}-x-generic", mime.type_()));
    }
    names.push("text-x-generic".into());
    names
}

/// "512 B", "12.3 kB", "4.5 MB", "1.2 GB": decimal units, like COSMIC Files.
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["kB", "MB", "GB", "TB", "PB"];
    if bytes < 1000 {
        return format!("{bytes} B");
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "only three significant digits are shown"
    )]
    let mut size = bytes as f64 / 1000.0;
    let mut unit = 0;
    // 999.5 and up would round to "1000", so it's shown in the next unit instead.
    while size >= 999.5 && unit < UNITS.len() - 1 {
        size /= 1000.0;
        unit += 1;
    }
    if size >= 100.0 {
        format!("{size:.0} {}", UNITS[unit])
    } else {
        format!("{size:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_names_are_stripped() {
        assert_eq!(strip_partial("movie.mkv.part"), Some("movie.mkv"));
        assert_eq!(strip_partial("setup.EXE.crdownload"), Some("setup.EXE"));
        assert_eq!(
            strip_partial("Unconfirmed 12345.crdownload"),
            Some("Unconfirmed 12345")
        );
        assert_eq!(strip_partial(".part"), None);
        assert_eq!(strip_partial("notes.txt"), None);
    }

    #[test]
    fn chromium_placeholders_are_recognised() {
        assert!(is_unconfirmed("Unconfirmed 986350.crdownload"));
        assert!(is_unconfirmed("Unconfirmed 75252.crdownload"));
        assert!(!is_unconfirmed("Unconfirmed .crdownload"));
        assert!(!is_unconfirmed("Unconfirmed draft.pdf.crdownload"));
        assert!(!is_unconfirmed("movie.mp4.crdownload"));
        assert!(!is_unconfirmed("Unconfirmed 986350.part"));
    }

    /// What Brave and Chrome leave in the folder today: a placeholder name and no record in the
    /// browser's database, so the download counts up under a generic label.
    #[test]
    fn unconfirmed_download_is_in_progress_without_a_total() {
        let dir = std::env::temp_dir().join(format!("ds-unconfirmed-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Unconfirmed 80700.crdownload"), vec![0u8; 4096]).unwrap();

        let Scan { files, downloading } = scan(&dir, 10);
        fs::remove_dir_all(&dir).unwrap();

        assert!(files.is_empty());
        assert_eq!(downloading.len(), 1);
        assert!(downloading[0].unconfirmed);
        let progress = downloading[0].progress.unwrap();
        assert_eq!(progress.received, 4096);
        assert_eq!(progress.total, None);
        assert_eq!(progress.state, State::Active);
    }

    #[test]
    fn rates_follow_how_fast_a_file_grows() {
        let entry = |received| Entry {
            path: PathBuf::from("/d/Unconfirmed 1.crdownload"),
            name: "Unconfirmed 1".into(),
            unconfirmed: true,
            icon_names: Vec::new(),
            progress: Some(Progress {
                received,
                total: None,
                rate: None,
                state: State::Active,
            }),
            picture: None,
        };
        let rate = |entries: &[Entry]| entries[0].progress.unwrap().rate;
        let mut rates = Rates::default();
        let start = Instant::now();

        // First sight: nothing to compare with yet.
        let mut entries = [entry(1_000_000)];
        rates.update(&mut entries, start);
        assert_eq!(rate(&entries), None);

        // 2 MB in a second.
        let mut entries = [entry(3_000_000)];
        rates.update(&mut entries, start + Duration::from_secs(1));
        assert_eq!(rate(&entries), Some(2_000_000));

        // A scan right after keeps the measurement instead of dividing by almost nothing.
        let mut entries = [entry(3_000_100)];
        rates.update(&mut entries, start + Duration::from_millis(1010));
        assert_eq!(rate(&entries), Some(2_000_000));

        // Slows to 1 MB/s: smoothed, so it moves partway.
        let mut entries = [entry(4_000_000)];
        rates.update(&mut entries, start + Duration::from_secs(2));
        assert_eq!(rate(&entries), Some(1_700_000));

        // Stalled downloads don't show a speed.
        let mut entries = [entry(5_000_000)];
        entries[0].progress.as_mut().unwrap().state = State::Stalled;
        rates.update(&mut entries, start + Duration::from_secs(3));
        assert_eq!(rate(&entries), None);

        // Started over: smaller than before, so measuring starts again.
        let mut entries = [entry(10)];
        rates.update(&mut entries, start + Duration::from_secs(4));
        assert_eq!(rate(&entries), None);
    }

    #[test]
    fn records_are_found_through_symlinks_and_by_name() {
        let record = |current: &str| chromium::Download {
            current_path: PathBuf::from(current),
            target_path: PathBuf::from("/real/Downloads/a.iso"),
            total: Some(10),
            interrupted: false,
        };
        let mut downloads = HashMap::new();
        downloads.insert(
            PathBuf::from("/real/Downloads/a.iso.crdownload"),
            record("/real/Downloads/a.iso.crdownload"),
        );

        // Seen through a symlinked folder that doesn't resolve here: matched by name.
        let seen = Path::new("/home/me/Downloads/a.iso.crdownload");
        assert_eq!(find_download(&downloads, seen).unwrap().total, Some(10));

        // Two records with the same name: no guess.
        downloads.insert(
            PathBuf::from("/other/a.iso.crdownload"),
            record("/other/a.iso.crdownload"),
        );
        assert!(find_download(&downloads, seen).is_none());
    }

    #[test]
    fn mime_icon_comes_first() {
        let names = icon_names(Path::new("photo.png"), false);
        assert_eq!(names[0], "image-png");
        assert_eq!(names[1], "image-x-generic");
        assert_eq!(names.last().unwrap(), "text-x-generic");
        assert_eq!(icon_names(Path::new("stuff"), true), ["folder"]);
    }

    #[test]
    fn sizes_are_readable() {
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(12_345), "12.3 kB");
        assert_eq!(format_size(4_500_000), "4.5 MB");
        assert_eq!(format_size(250_000_000), "250 MB");
        assert_eq!(format_size(1_234_000_000), "1.2 GB");
        assert_eq!(format_size(999_800), "1.0 MB");
        assert_eq!(format_size(999_400), "999 kB");
    }

    #[test]
    fn firefox_placeholder_is_hidden() {
        let dir = std::env::temp_dir().join(format!("ds-recent-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("big.iso"), b"").unwrap();
        fs::write(dir.join("big.iso.part"), vec![0u8; 2048]).unwrap();
        fs::write(dir.join("done.txt"), b"hi").unwrap();

        let Scan { files, downloading } = scan(&dir, 10);
        fs::remove_dir_all(&dir).unwrap();

        assert_eq!(downloading.len(), 1);
        let big = &downloading[0];
        assert_eq!(big.name, "big.iso");
        let progress = big.progress.unwrap();
        assert_eq!(progress.received, 2048);
        assert_eq!(progress.total, None);
        assert_eq!(progress.state, State::Active);
        assert_eq!(big.icon_names, icon_names(Path::new("big.iso"), false));
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name, "done.txt");
        assert!(files[0].progress.is_none());
    }
}
