use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use tempfile::TempDir;

/// A requested output whose parent directory is resolved once.
pub(crate) struct OutputPath {
    dir: PathBuf,
    requested: PathBuf,
}

impl OutputPath {
    pub(crate) fn resolve(requested: &Path) -> Result<Self> {
        let parent = requested.parent().context("missing output directory")?;
        let dir = fs_err::canonicalize(Path::new(".").join(parent))?;
        Ok(Self {
            dir,
            requested: requested.to_path_buf(),
        })
    }

    pub(crate) fn dir(&self) -> &Path {
        &self.dir
    }

    fn unoccupied_file(&self) -> Result<PathBuf> {
        let name = self
            .requested
            .file_name()
            .context("missing output filename")?;
        let path = self.requested.as_os_str().as_encoded_bytes();
        ensure!(path.ends_with(name.as_encoded_bytes()), "expected a file");
        let output = self.dir.join(name);
        match fs_err::symlink_metadata(&output) {
            Ok(_) => anyhow::bail!("{} already exists", output.display()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(output),
            Err(e) => Err(e.into()),
        }
    }
}

/// A new file staged beside its output and linked into place without replacing anything.
pub(crate) struct StagedFile {
    work: TempDir,
    image: PathBuf,
    output: PathBuf,
}

impl StagedFile {
    pub(crate) fn new(requested: &OutputPath, image_name: &str, what: &str) -> Result<Self> {
        let dir = requested.dir();
        let output = requested.unoccupied_file()?;
        let work = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(dir)
            .with_context(|| format!("staging {what} in {}", dir.display()))?;
        let image = work.path().join(image_name);
        Ok(Self {
            work,
            image,
            output,
        })
    }

    pub(crate) fn work(&self) -> &Path {
        self.work.path()
    }

    pub(crate) fn image(&self) -> &Path {
        &self.image
    }

    pub(crate) fn publish(self) -> Result<()> {
        fs_err::hard_link(self.image, self.output)?;
        Ok(())
    }
}

/// An owner-only directory for tool inputs, outside the output directory.
pub(crate) fn private_dir(temp_root: &Path, output: &OutputPath, what: &str) -> Result<TempDir> {
    let root = fs_err::canonicalize(temp_root)?;
    ensure!(
        !root.starts_with(output.dir()),
        "TMPDIR must not be the output directory or lie under it"
    );
    tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(&root)
        .with_context(|| format!("staging {what} inputs in the system temp directory"))
}

/// The new output directory, claimed empty at the start and removed again, if still empty, unless published.
struct OutputClaim {
    path: PathBuf,
    published: bool,
}

impl Drop for OutputClaim {
    fn drop(&mut self) {
        if !self.published {
            let _ = std::fs::remove_dir(&self.path);
        }
    }
}

/// A new directory staged beside its output and renamed onto the claimed output.
pub(crate) struct StagedDir {
    claim: OutputClaim,
    staging: TempDir,
}

impl StagedDir {
    pub(crate) fn new(requested: &Path) -> Result<Self> {
        let name = requested
            .file_name()
            .context("output needs a directory name")?;
        let parent = requested
            .parent()
            .context("output needs a parent directory")?;
        let parent = fs_err::canonicalize(Path::new(".").join(parent))?;
        let path = parent.join(name);
        fs_err::create_dir(&path)?;
        let claim = OutputClaim {
            path,
            published: false,
        };
        let staging = tempfile::tempdir_in(&parent)?;
        Ok(Self { claim, staging })
    }

    pub(crate) fn work(&self) -> &Path {
        self.staging.path()
    }

    pub(crate) fn publish(mut self) -> Result<()> {
        let mode = fs_err::metadata(&self.claim.path)?.permissions();
        fs_err::set_permissions(self.staging.path(), mode)?;
        fs_err::rename(self.staging.path(), &self.claim.path)?;
        self.claim.published = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn staged_file(requested: &Path) -> Result<StagedFile> {
        StagedFile::new(&OutputPath::resolve(requested)?, "disk.raw", "disk")
    }

    #[test]
    fn publishes_to_original_directory_after_symlink_redirect() -> Result<()> {
        let work = tempfile::tempdir()?;
        let tree = work.path().join("tree");
        fs_err::create_dir(&tree)?;
        let alias = work.path().join("alias");
        std::os::unix::fs::symlink(work.path(), &alias)?;
        let disk = staged_file(&alias.join("disk.raw"))?;
        fs_err::remove_file(&alias)?;
        std::os::unix::fs::symlink(&tree, &alias)?;
        fs_err::write(disk.image(), b"disk")?;
        disk.publish()?;
        assert_eq!(fs_err::read(work.path().join("disk.raw"))?, b"disk");
        assert!(!tree.join("disk.raw").try_exists()?);
        Ok(())
    }

    #[test]
    fn rejects_occupied_destinations_before_staging() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let output = dir.path().join("disk.raw");
        assert!(staged_file(&dir.path().join("disk.raw/")).is_err());
        let trailing_slash = staged_file(&dir.path().join("disk.raw/")).err();
        assert_eq!(
            trailing_slash.map(|e| e.to_string()).as_deref(),
            Some("expected a file")
        );
        fs_err::write(&output, b"existing")?;
        assert!(staged_file(&output).is_err());
        let dangling = dir.path().join("dangling");
        std::os::unix::fs::symlink("missing", &dangling)?;
        assert!(staged_file(&dangling).is_err());
        Ok(())
    }

    #[test]
    fn names_what_it_stages_when_the_output_directory_is_gone() -> Result<()> {
        let parent = tempfile::tempdir()?;
        let dir = parent.path().join("out");
        fs_err::create_dir(&dir)?;
        let output = OutputPath::resolve(&dir.join("disk.raw"))?;
        fs_err::remove_dir(&dir)?;
        let error = StagedFile::new(&output, "disk.raw", "root disk").err();
        let error = format!(
            "{:#}",
            error.context("a missing directory cannot hold staging")?
        );
        assert!(error.starts_with(&format!("staging root disk in {}", output.dir().display())));
        Ok(())
    }

    #[test]
    fn preserves_output_created_after_staging() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let output = dir.path().join("disk.raw");
        let disk = staged_file(&output)?;
        fs_err::write(disk.image(), b"disk")?;
        fs_err::write(&output, b"existing")?;
        assert!(disk.publish().is_err());
        assert_eq!(fs_err::read(&output)?, b"existing");
        Ok(())
    }

    fn inputs_dir(requested: &Path, temp_root: &Path) -> Result<TempDir> {
        private_dir(temp_root, &OutputPath::resolve(requested)?, "boot disk")
    }

    #[test]
    fn stages_files_and_tool_inputs_owner_only() -> Result<()> {
        let (dir, temp_root) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let disk = staged_file(&dir.path().join("disk.raw"))?;
        let inputs = inputs_dir(&dir.path().join("disk.raw"), temp_root.path())?;
        for staged in [disk.work(), inputs.path()] {
            assert_eq!(
                fs_err::metadata(staged)?.permissions().mode() & 0o777,
                0o700
            );
        }
        Ok(())
    }

    #[test]
    fn refuses_inputs_under_the_output_directory() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let error = inputs_dir(&dir.path().join("boot.raw"), dir.path());
        assert!(error.is_err_and(|e| e.to_string().contains("TMPDIR")));
        assert_eq!(fs_err::read_dir(dir.path())?.count(), 0);
        Ok(())
    }

    #[test]
    fn refuses_a_tmpdir_symlink_that_resolves_into_the_output_directory() -> Result<()> {
        let (dir, elsewhere) = (tempfile::tempdir()?, tempfile::tempdir()?);
        fs_err::create_dir(dir.path().join("sub"))?;
        let link = elsewhere.path().join("link");
        std::os::unix::fs::symlink(dir.path().join("sub"), &link)?;
        let staged = inputs_dir(&dir.path().join("boot.raw"), &link);
        assert!(staged.is_err_and(|e| e.to_string().contains("TMPDIR")));
        assert_eq!(fs_err::read_dir(dir.path().join("sub"))?.count(), 0);
        assert_eq!(fs_err::read_dir(dir.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn stages_inputs_at_the_real_path_of_a_symlinked_tmpdir() -> Result<()> {
        let (dir, private) = (tempfile::tempdir()?, tempfile::tempdir()?);
        std::os::unix::fs::symlink(private.path(), dir.path().join("link"))?;
        let inputs = inputs_dir(&dir.path().join("boot.raw"), &dir.path().join("link"))?;
        let output_dir = fs_err::canonicalize(dir.path())?;
        assert!(!inputs.path().starts_with(&output_dir));
        assert!(inputs
            .path()
            .starts_with(fs_err::canonicalize(private.path())?));
        Ok(())
    }

    #[test]
    fn names_what_it_stages_when_the_temp_root_is_unusable() -> Result<()> {
        let (dir, elsewhere) = (tempfile::tempdir()?, tempfile::tempdir()?);
        let not_a_dir = elsewhere.path().join("file");
        fs_err::write(&not_a_dir, b"")?;
        let error = inputs_dir(&dir.path().join("boot.raw"), &not_a_dir).err();
        let error = format!("{:#}", error.context("a file is not a temp root")?);
        assert!(error.contains("staging boot disk inputs in the system temp directory"));
        Ok(())
    }

    #[test]
    fn refuses_outputs_without_a_name() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let up = dir.path().join("..");
        let message = |error: Option<anyhow::Error>| error.map(|e| e.to_string());
        let missing_dir = message(OutputPath::resolve(Path::new("/")).err());
        assert_eq!(missing_dir.as_deref(), Some("missing output directory"));
        let missing_file = message(staged_file(&up).err());
        assert_eq!(missing_file.as_deref(), Some("missing output filename"));
        for unnamed in [up.as_path(), Path::new("/")] {
            let missing_name = message(StagedDir::new(unnamed).err());
            assert_eq!(
                missing_name.as_deref(),
                Some("output needs a directory name")
            );
        }
        Ok(())
    }

    #[test]
    fn accepts_a_trailing_slash_on_the_output_directory() -> Result<()> {
        let parent = tempfile::tempdir()?;
        let staged = StagedDir::new(&parent.path().join("launch/"))?;
        fs_err::write(staged.work().join("measurements.json"), b"{}")?;
        staged.publish()?;
        assert!(parent.path().join("launch/measurements.json").is_file());
        Ok(())
    }

    #[test]
    fn refuses_any_existing_output_path() -> Result<()> {
        let parent = tempfile::tempdir()?;
        let file = parent.path().join("file");
        fs_err::write(&file, b"existing")?;
        let empty_dir = parent.path().join("dir");
        fs_err::create_dir(&empty_dir)?;
        let dangling = parent.path().join("dangling");
        std::os::unix::fs::symlink("missing", &dangling)?;
        assert!(StagedDir::new(&file).is_err());
        assert!(StagedDir::new(&empty_dir).is_err());
        assert!(StagedDir::new(&dangling).is_err());
        assert_eq!(fs_err::read_dir(parent.path())?.count(), 3);
        assert!(empty_dir.is_dir());
        Ok(())
    }

    #[test]
    fn claim_blocks_other_writers_and_vanishes_on_failure() -> Result<()> {
        let parent = tempfile::tempdir()?;
        let output = parent.path().join("launch");
        let staged = StagedDir::new(&output)?;
        assert!(fs_err::create_dir(&output).is_err());
        drop(staged);
        assert_eq!(fs_err::read_dir(parent.path())?.count(), 0);
        Ok(())
    }

    #[test]
    fn keeps_files_another_writer_put_in_the_claim() -> Result<()> {
        let parent = tempfile::tempdir()?;
        let output = parent.path().join("launch");
        let staged = StagedDir::new(&output)?;
        fs_err::write(staged.work().join("measurements.json"), b"new")?;
        fs_err::write(output.join("measurements.json"), b"existing")?;
        assert!(staged.publish().is_err());
        assert_eq!(fs_err::read(output.join("measurements.json"))?, b"existing");
        Ok(())
    }

    #[test]
    fn publishes_with_plain_mkdir_mode() -> Result<()> {
        let parent = tempfile::tempdir()?;
        let plain = parent.path().join("plain");
        fs_err::create_dir(&plain)?;
        let output = parent.path().join("launch");
        let staged = StagedDir::new(&output)?;
        fs_err::write(staged.work().join("measurements.json"), b"{}")?;
        staged.publish()?;
        assert_eq!(
            fs_err::metadata(&output)?.permissions(),
            fs_err::metadata(&plain)?.permissions()
        );
        assert_eq!(fs_err::read_dir(parent.path())?.count(), 2);
        Ok(())
    }
}
