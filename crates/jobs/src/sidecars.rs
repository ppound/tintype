//! Keeping XMP sidecars and the catalog in step.
//!
//! A sidecar that changed since Tintype last read or wrote it was edited by
//! something else (PhotoStat, another app, a copy from elsewhere): it wins,
//! and its rating, tags and people are imported. When writing is on, a
//! photo's sidecar is rewritten after every edit in Tintype, and created for
//! photos that have metadata but no sidecar yet. Photos are never touched.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::Metadata;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::Serialize;
use tintype_catalog::{Catalog, SidecarStamp};
use tintype_meta::xmp;

#[derive(Debug, Clone, Default, Serialize)]
pub struct SidecarReport {
    /// Sidecars whose metadata was read into the catalog.
    pub imported: u64,
    /// Sidecars created or updated.
    pub written: u64,
    /// Sidecars that could not be read or written (invalid XMP, read-only folder).
    pub failed: u64,
    /// Photos whose metadata changed; the caller reindexes these.
    #[serde(skip)]
    pub changed_photos: Vec<i64>,
}

impl SidecarReport {
    fn add(&mut self, other: SidecarReport) {
        self.imported += other.imported;
        self.written += other.written;
        self.failed += other.failed;
        self.changed_photos.extend(other.changed_photos);
    }
}

/// The sidecar's current stamp, or `None` if it doesn't exist.
fn stamp(photo: &Path) -> Option<SidecarStamp> {
    stamp_of(&std::fs::metadata(xmp::sidecar_path(photo)).ok()?)
}

pub(crate) fn stamp_of(md: &Metadata) -> Option<SidecarStamp> {
    let mtime_ns = md.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_nanos() as i64;
    Some(SidecarStamp { mtime_ns, size: md.len() })
}

/// Stamps of every `.xmp` in a folder, from one listing: on a network share
/// that is one request per folder instead of one per photo.
fn folder_stamps(dir: &Path) -> Option<HashMap<OsString, SidecarStamp>> {
    let mut out = HashMap::new();
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let name = entry.file_name();
        if is_sidecar(Path::new(&name))
            && let Some(stamp) = entry.metadata().ok().as_ref().and_then(stamp_of)
        {
            out.insert(name, stamp);
        }
    }
    Some(out)
}

pub(crate) fn is_sidecar(path: &Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("xmp"))
}

/// The sidecars a scan's walk passed, by folder. Folders it could not list
/// completely are left out, and [`sync_sidecars`] lists those itself.
#[derive(Debug, Clone, Default)]
pub struct SidecarListing {
    folders: HashMap<PathBuf, HashMap<OsString, SidecarStamp>>,
}

impl SidecarListing {
    pub(crate) fn add(&mut self, dir: PathBuf, sidecars: HashMap<OsString, SidecarStamp>) {
        self.folders.insert(dir, sidecars);
    }

    fn folder(&self, dir: &Path) -> Option<&HashMap<OsString, SidecarStamp>> {
        self.folders.get(dir)
    }
}

/// How [`sync_sidecars`] treats sidecars nobody else changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncMode {
    /// Only read changed sidecars (writing is off).
    ReadOnly,
    /// Also create missing sidecars for photos with metadata (after a scan).
    Write,
    /// Also rewrite unchanged sidecars that disagree with the catalog (writing
    /// was just turned on, so edits made while it was off are caught up).
    CatchUp,
}

/// Brings sidecars of photos under `roots` in step with the catalog (see the
/// module docs). Folders in `listed` are not listed again; pass an empty
/// listing when no scan just walked them.
pub fn sync_sidecars(
    catalog: &mut Catalog,
    roots: &[PathBuf],
    mode: SyncMode,
    listed: &SidecarListing,
) -> Result<SidecarReport, tintype_catalog::Error> {
    let with_metadata = catalog.photos_with_user_metadata()?;
    let mut photos: Vec<(i64, String, Option<SidecarStamp>)> = catalog
        .sidecar_stamps()?
        .into_iter()
        .filter(|(_, (path, _))| roots.iter().any(|r| Path::new(path).starts_with(r)))
        .map(|(id, (path, recorded))| (id, path, recorded))
        .collect();
    // By folder, so each folder is listed once.
    photos.sort_by(|a, b| a.1.cmp(&b.1));
    let mut listing: Option<(PathBuf, Option<HashMap<OsString, SidecarStamp>>)> = None;
    let mut report = SidecarReport::default();
    for (id, path, recorded) in photos {
        let photo = Path::new(&path);
        let dir = photo.parent().unwrap_or(Path::new(""));
        let walked = listed.folder(dir);
        if walked.is_none() && listing.as_ref().is_none_or(|(d, _)| d != dir) {
            listing = Some((dir.to_path_buf(), folder_stamps(dir)));
        }
        let sidecar_name = xmp::sidecar_path(photo).file_name().map(OsString::from);
        let stamps = walked.or_else(|| listing.as_ref().and_then(|(_, stamps)| stamps.as_ref()));
        let current = match (stamps, sidecar_name) {
            (Some(stamps), Some(name)) => stamps.get(&name).copied(),
            _ => stamp(photo),
        };
        if current.is_some() && current != recorded {
            report.add(import(catalog, id, photo)?);
            continue;
        }
        if current.is_none() && recorded.is_some() {
            catalog.set_sidecar_stamp(id, None)?;
        }
        let stale = match (mode, current) {
            (SyncMode::ReadOnly, _) => false,
            (_, None) => with_metadata.contains(&id),
            (SyncMode::Write, Some(_)) => false,
            (SyncMode::CatchUp, Some(_)) => {
                let ours = catalog.sidecar_for(id)?;
                xmp::read_sidecar(photo).ok().flatten().is_none_or(|s| !same(&s, &ours))
            }
        };
        if stale {
            // Another app may have created it since the folder was listed: it wins.
            if current.is_none() && stamp(photo).is_some() {
                report.add(import(catalog, id, photo)?);
                continue;
            }
            report.add(write_one(catalog, id, photo)?);
        }
    }
    Ok(report)
}

/// Imports the sidecars of `ids` that changed since Tintype last saw them,
/// so an edit about to be made in Tintype starts from them.
pub fn import_changed(catalog: &mut Catalog, ids: &[i64]) -> Result<SidecarReport, tintype_catalog::Error> {
    let stamps = catalog.sidecar_stamps()?;
    let mut report = SidecarReport::default();
    for id in ids {
        if let Some((path, recorded)) = stamps.get(id) {
            let current = stamp(Path::new(path));
            if current.is_some() && current != *recorded {
                report.add(import(catalog, *id, Path::new(path))?);
            }
        }
    }
    Ok(report)
}

/// Writes the sidecars of `ids` from the catalog.
pub fn write_sidecars(catalog: &mut Catalog, ids: &[i64]) -> Result<SidecarReport, tintype_catalog::Error> {
    let paths = catalog.paths(ids)?;
    let mut report = SidecarReport::default();
    for (id, path) in paths {
        report.add(write_one(catalog, id, Path::new(&path))?);
    }
    Ok(report)
}

/// Same rating, tags and people, in any order.
fn same(a: &xmp::Sidecar, b: &xmp::Sidecar) -> bool {
    let sorted = |v: &[String]| {
        let mut v = v.to_vec();
        v.sort();
        v
    };
    a.rating == b.rating && sorted(&a.tags) == sorted(&b.tags) && sorted(&a.people) == sorted(&b.people)
}

fn import(catalog: &mut Catalog, id: i64, photo: &Path) -> Result<SidecarReport, tintype_catalog::Error> {
    let mut report = SidecarReport::default();
    let Some(stamp) = stamp(photo) else { return Ok(report) };
    match xmp::read_sidecar(photo) {
        Ok(Some(sidecar)) => {
            catalog.apply_sidecar(id, &sidecar, stamp)?;
            report.imported = 1;
            report.changed_photos.push(id);
        }
        Ok(None) => {}
        Err(e) => {
            tracing::warn!(photo = %photo.display(), "unreadable sidecar: {e}");
            // Don't retry until the file changes again.
            catalog.set_sidecar_stamp(id, Some(stamp))?;
            report.failed = 1;
        }
    }
    Ok(report)
}

fn write_one(catalog: &mut Catalog, id: i64, photo: &Path) -> Result<SidecarReport, tintype_catalog::Error> {
    let mut report = SidecarReport::default();
    let sidecar = catalog.sidecar_for(id)?;
    // Nothing to say and no sidecar to correct: don't create an empty one.
    if sidecar.is_empty() && stamp(photo).is_none() {
        return Ok(report);
    }
    match xmp::write_sidecar(photo, &sidecar) {
        Ok(()) => {
            catalog.set_sidecar_stamp(id, stamp(photo))?;
            report.written = 1;
        }
        Err(e) => {
            tracing::warn!(photo = %photo.display(), "could not write sidecar: {e}");
            report.failed = 1;
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use tintype_testkit::JpegSpec;
    use xmp::Sidecar;

    fn scan(cat: &mut Catalog, root: &Path) {
        crate::scan(cat, &[root.to_path_buf()], &Default::default(), &AtomicBool::new(false), &mut |_| {}).unwrap();
    }

    fn sc(rating: Option<u8>, tags: &[&str], people: &[&str]) -> Sidecar {
        Sidecar {
            rating,
            tags: tags.iter().map(|s| s.to_string()).collect(),
            people: people.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn import_edit_write_and_reimport() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let (a, b) = (root.join("a.jpg"), root.join("b.jpg"));
        JpegSpec::canon().write(&a);
        JpegSpec::nikon().write(&b);
        xmp::write_sidecar(&a, &sc(Some(4), &["Barn"], &["Grace"])).unwrap();
        let photo_bytes = std::fs::read(&a).unwrap();

        let mut cat = Catalog::open_in_memory().unwrap();
        scan(&mut cat, &root);
        let r = sync_sidecars(&mut cat, std::slice::from_ref(&root), SyncMode::Write, &Default::default()).unwrap();
        assert_eq!((r.imported, r.written, r.failed), (1, 0, 0), "b has no metadata, so no sidecar");
        let ida = cat.get_by_path(&a.display().to_string()).unwrap().unwrap().id;
        let idb = cat.get_by_path(&b.display().to_string()).unwrap().unwrap().id;
        let rec = cat.get(ida).unwrap().unwrap();
        assert_eq!(
            (rec.rating, rec.tags.clone(), rec.people.clone()),
            (Some(4), vec!["Barn".into()], vec!["Grace".into()])
        );
        assert!(!xmp::sidecar_path(&b).exists());

        // Nothing changed: nothing to do.
        let r = sync_sidecars(&mut cat, std::slice::from_ref(&root), SyncMode::Write, &Default::default()).unwrap();
        assert_eq!((r.imported, r.written), (0, 0));

        // Edits in Tintype are written out; b gets its first sidecar.
        cat.set_rating(ida, Some(2)).unwrap();
        cat.edit_tags(&[idb], &["new".into()], &[]).unwrap();
        let r = write_sidecars(&mut cat, &[ida, idb]).unwrap();
        assert_eq!(r.written, 2);
        assert_eq!(xmp::read_sidecar(&a).unwrap(), Some(sc(Some(2), &["Barn"], &["Grace"])));
        assert_eq!(xmp::read_sidecar(&b).unwrap(), Some(sc(None, &["new"], &[])));
        assert_eq!(
            sync_sidecars(&mut cat, std::slice::from_ref(&root), SyncMode::Write, &Default::default())
                .unwrap()
                .imported,
            0,
            "our own writes"
        );

        // Another app edits a's sidecar: the next sync imports it.
        std::thread::sleep(std::time::Duration::from_millis(20));
        xmp::write_sidecar(&a, &sc(Some(5), &["Farm", "Barn"], &["Grace"])).unwrap();
        let r = import_changed(&mut cat, &[ida, idb]).unwrap();
        assert_eq!((r.imported, r.changed_photos.clone()), (1, vec![ida]));
        assert_eq!(cat.get(ida).unwrap().unwrap().rating, Some(5));

        assert_eq!(std::fs::read(&a).unwrap(), photo_bytes, "the photo itself is untouched");
    }

    #[test]
    fn folder_listing_matches_single_stat() {
        let dir = tempfile::tempdir().unwrap();
        let photo = dir.path().join("a.JPG");
        xmp::write_sidecar(&photo, &sc(Some(1), &[], &[])).unwrap();
        let listed = folder_stamps(dir.path()).unwrap();
        assert_eq!(listed.get(&OsString::from("a.JPG.xmp")).copied(), stamp(&photo));
    }

    #[test]
    fn writing_off_only_reads() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        JpegSpec::canon().write(&root.join("a.jpg"));
        let mut cat = Catalog::open_in_memory().unwrap();
        scan(&mut cat, &root);
        let id = cat.get_by_path(&root.join("a.jpg").display().to_string()).unwrap().unwrap().id;
        cat.set_rating(id, Some(3)).unwrap();
        let r = sync_sidecars(&mut cat, std::slice::from_ref(&root), SyncMode::ReadOnly, &Default::default()).unwrap();
        assert_eq!(r.written, 0);
        assert!(!xmp::sidecar_path(&root.join("a.jpg")).exists());
    }

    #[test]
    fn invalid_sidecar_is_reported_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        JpegSpec::canon().write(&root.join("a.jpg"));
        std::fs::write(xmp::sidecar_path(&root.join("a.jpg")), "<x:xmpmeta").unwrap();
        let mut cat = Catalog::open_in_memory().unwrap();
        scan(&mut cat, &root);
        assert_eq!(
            sync_sidecars(&mut cat, std::slice::from_ref(&root), SyncMode::Write, &Default::default()).unwrap().failed,
            1
        );
        assert_eq!(
            sync_sidecars(&mut cat, std::slice::from_ref(&root), SyncMode::Write, &Default::default()).unwrap().failed,
            0
        );
    }

    #[test]
    fn sync_uses_the_scans_listing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(dir.path()).unwrap();
        let (a, b) = (root.join("x").join("a.jpg"), root.join("x").join("b.jpg"));
        JpegSpec::canon().write(&a);
        JpegSpec::nikon().write(&b);
        xmp::write_sidecar(&a, &sc(Some(4), &[], &[])).unwrap();
        let mut cat = Catalog::open_in_memory().unwrap();
        let roots = [root.clone()];
        let listed = crate::scan(&mut cat, &roots, &Default::default(), &AtomicBool::new(false), &mut |_| {})
            .unwrap()
            .sidecar_listing;
        assert_eq!(listed.folder(&root.join("x")), folder_stamps(&root.join("x")).as_ref());

        // b was rated here, and another app creates its sidecar after the walk: that one wins.
        let idb = cat.get_by_path(&b.display().to_string()).unwrap().unwrap().id;
        cat.set_rating(idb, Some(1)).unwrap();
        xmp::write_sidecar(&b, &sc(Some(5), &[], &[])).unwrap();
        let r = sync_sidecars(&mut cat, &roots, SyncMode::Write, &listed).unwrap();
        assert_eq!((r.imported, r.written, r.failed), (2, 0, 0));
        assert_eq!(cat.get(idb).unwrap().unwrap().rating, Some(5));
    }
}
