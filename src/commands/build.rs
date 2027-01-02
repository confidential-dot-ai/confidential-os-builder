use std::path::{Path, PathBuf};

mod disk;
mod root_disk;
mod staging;

use crate::BuildArgs;

pub fn run(args: &BuildArgs) -> anyhow::Result<()> {
    if args.root_disk {
        return root_disk::build_root_disk(args);
    }
    disk::build_disk(args)
}

/// The base image's mkosi config dir, with its `mkosi.output/` created.
fn base_config_dir() -> anyhow::Result<PathBuf> {
    let mkosi_dir = PathBuf::from("mkosi/base");
    if !mkosi_dir.exists() {
        anyhow::bail!("mkosi config dir not found: {}", mkosi_dir.display());
    }
    // mkosi v27 writes artifacts to mkosi.output/ only if it exists.
    fs_err::create_dir_all(mkosi_dir.join("mkosi.output"))?;
    Ok(mkosi_dir)
}

/// The mkosi arguments that shape the image content, the same for both builds.
fn image_content_args(args: &BuildArgs, profiles: &[String]) -> anyhow::Result<Vec<String>> {
    let mut content = Vec::new();
    for pkg in &args.package {
        content.push(format!("--package={pkg}"));
    }
    if let Some(ref script) = args.script {
        // mkosi resolves --postinst-script relative to --directory.
        let canonical = script.canonicalize()?;
        content.push(format!("--postinst-script={}", canonical.display()));
        content.push("--with-network=yes".to_string());
    }
    for profile in profiles {
        content.push(format!("--profile={profile}"));
    }
    Ok(content)
}

/// mkosi arguments that rebuild the config in `mkosi_dir`, replacing its previous output.
fn forced_build_args(mkosi_dir: &Path) -> Vec<String> {
    vec![
        "--directory".to_string(),
        mkosi_dir.to_string_lossy().into_owned(),
        "--force".to_string(),
    ]
}

fn human_size(path: &Path) -> anyhow::Result<String> {
    let bytes = fs_err::metadata(path)?.len();
    Ok(humansize::format_size(bytes, humansize::BINARY))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn build_args(cli: &[&str]) -> BuildArgs {
        use clap::{Args, FromArgMatches};
        let matches = BuildArgs::augment_args(clap::Command::new("build"))
            .try_get_matches_from(cli)
            .unwrap();
        BuildArgs::from_arg_matches(&matches).unwrap()
    }

    pub(super) fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn image_content_args_pass_packages_script_and_profiles_in_order() {
        let dir = TempDir::new().unwrap();
        let script = dir.path().join("postinst");
        fs_err::write(&script, "").unwrap();
        let canonical = script.canonicalize().unwrap();
        let script = script.to_str().unwrap();
        let args = build_args(&["build", "--package", "a,b", "--script", script]);
        let content = image_content_args(&args, &strings(&["attest", "ta"])).unwrap();
        let postinst = format!("--postinst-script={}", canonical.display());
        let expected = [
            "--package=a",
            "--package=b",
            &postinst,
            "--with-network=yes",
            "--profile=attest",
            "--profile=ta",
        ];
        assert_eq!(content, strings(&expected));
    }
}
