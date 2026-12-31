//! `cargo xtask ami`: turn the disk image into an EBS snapshot and register an arm64 UEFI AMI
//! (Requirements 12.3, 12.7).
//!
//! Two ways to make the snapshot (`--via`):
//! - `coldsnap`: write the image straight into a snapshot through the EBS direct APIs with
//!   [coldsnap](https://github.com/awslabs/coldsnap). Takes seconds for a small image and needs
//!   no S3 bucket or `vmimport` role. Requires `cargo install --locked coldsnap`.
//! - `s3`: upload to S3 and run `ec2 import-snapshot` (several minutes; needs `--bucket` and the
//!   `vmimport` service role).
//!
//! Without `--via`, `s3` is used when `--bucket` is given and `coldsnap` otherwise.
use crate::cli::{Opts, capture, run, workspace_root};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// How the snapshot is created.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    Coldsnap,
    S3,
}

/// Picks the snapshot method from `--via`, defaulting by whether `--bucket` was given.
///
/// # Errors
/// Returns a message naming the bad `--via` value, or an S3-only option used with coldsnap.
pub fn choose_via(via: Option<&str>, bucket: bool, key: bool) -> Result<Via, String> {
    let v = match via {
        Some("coldsnap") => Via::Coldsnap,
        Some("s3") => Via::S3,
        Some(other) => return Err(format!("invalid value `--via`: `{other}` (expected `coldsnap` or `s3`)")),
        None if bucket => Via::S3,
        None => Via::Coldsnap,
    };
    if v == Via::Coldsnap && (bucket || key) {
        return Err("`--bucket` and `--key` only apply to `--via s3`".into());
    }
    Ok(v)
}

fn aws(region: Option<&str>) -> Command {
    let mut c = Command::new("aws");
    if let Some(r) = region {
        c.args(["--region", r]);
    }
    c
}

/// Arguments for `coldsnap upload`, which prints the snapshot id once it is completed.
#[must_use]
pub fn coldsnap_args(region: Option<&str>, image: &Path) -> Vec<String> {
    let mut a = Vec::new();
    if let Some(r) = region {
        a.extend(["--region".to_owned(), r.to_owned()]);
    }
    a.extend(["upload", "--wait", "--no-progress", "--description", "quack"].map(str::to_owned));
    a.push(image.display().to_string());
    a
}

/// The snapshot id in `coldsnap upload` output.
fn snapshot_id(out: &str) -> Option<&str> {
    out.split_whitespace().find(|w| w.starts_with("snap-"))
}

/// Arguments for `aws ec2 register-image`.
#[must_use]
pub fn register_args(name: &str, snapshot: &str) -> Vec<String> {
    let v = |s: &str| s.to_owned();
    vec![
        v("ec2"),
        v("register-image"),
        v("--name"),
        v(name),
        v("--architecture"),
        v("arm64"),
        v("--boot-mode"),
        v("uefi"),
        v("--ena-support"),
        v("--virtualization-type"),
        v("hvm"),
        v("--root-device-name"),
        v("/dev/xvda"),
        v("--block-device-mappings"),
        format!("DeviceName=/dev/xvda,Ebs={{SnapshotId={snapshot},VolumeType=gp3}}"),
        v("--query"),
        v("ImageId"),
        v("--output"),
        v("text"),
    ]
}

/// Arguments for `aws ec2 import-snapshot`.
#[must_use]
pub fn import_args(bucket: &str, key: &str) -> Vec<String> {
    let container = format!(
        "{{\"Description\":\"quack\",\"Format\":\"RAW\",\"UserBucket\":{{\"S3Bucket\":{bucket:?},\"S3Key\":{key:?}}}}}"
    );
    ["ec2", "import-snapshot", "--disk-container"]
        .iter()
        .map(|s| (*s).to_owned())
        .chain([container, "--query".into(), "ImportTaskId".into(), "--output".into(), "text".into()])
        .collect()
}

/// Checks the bucket name against the S3 naming rules.
///
/// # Errors
/// Returns a message naming the bucket.
pub fn check_bucket(b: &str) -> Result<(), String> {
    let ok = (3..=63).contains(&b.len())
        && b.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'.')
        && b.as_bytes()[0].is_ascii_alphanumeric()
        && b.as_bytes()[b.len() - 1].is_ascii_alphanumeric();
    if ok { Ok(()) } else { Err(format!("invalid value `--bucket`: `{b}` is not a valid S3 bucket name")) }
}

/// Runs the snapshot creation and registration; returns the AMI id.
///
/// # Errors
/// Returns a message on invalid options or any AWS CLI or coldsnap failure.
pub fn ami(args: Vec<String>) -> Result<String, String> {
    let opts = Opts::parse(args, &["via", "bucket", "image", "name", "region", "key"])?;
    let via = choose_via(opts.get("via"), opts.get("bucket").is_some(), opts.get("key").is_some())?;
    let image = opts
        .get("image")
        .map_or_else(|| workspace_root().join("target/quack/quack.img"), PathBuf::from);
    if !image.is_file() {
        return Err(format!("invalid value `--image`: `{}` does not exist (run `cargo xtask package`)", image.display()));
    }
    let name = opts.get("name").unwrap_or("quack");
    if name.len() < 3 || name.len() > 128 {
        return Err(format!("invalid value `--name`: `{name}` must be 3 to 128 characters"));
    }
    let region = opts.get("region");
    let snapshot = match via {
        Via::Coldsnap => snapshot_via_coldsnap(region, &image)?,
        Via::S3 => {
            let bucket = opts.require("bucket")?;
            check_bucket(bucket)?;
            snapshot_via_s3(region, bucket, opts.get("key"), &image)?
        }
    };
    println!("snapshot {snapshot}");
    let id = capture(aws(region).args(register_args(name, &snapshot)))?;
    println!("registered {id}");
    Ok(id)
}

fn snapshot_via_coldsnap(region: Option<&str>, image: &Path) -> Result<String, String> {
    let out = capture(Command::new("coldsnap").args(coldsnap_args(region, image))).map_err(|e| {
        if e.starts_with("cannot run") {
            format!("{e} (install it with `cargo install --locked coldsnap`)")
        } else {
            e
        }
    })?;
    snapshot_id(&out).map(str::to_owned).ok_or_else(|| format!("coldsnap printed no snapshot id: {out:?}"))
}

fn snapshot_via_s3(region: Option<&str>, bucket: &str, key: Option<&str>, image: &Path) -> Result<String, String> {
    let key = key.map_or_else(
        || format!("quack/{}", image.file_name().map_or("quack.img".into(), |f| f.to_string_lossy())),
        str::to_owned,
    );
    run(aws(region).args(["s3", "cp"]).arg(image).arg(format!("s3://{bucket}/{key}")))?;
    let task = capture(aws(region).args(import_args(bucket, &key)))?;
    println!("import task {task}");
    loop {
        let out = capture(aws(region).args([
            "ec2",
            "describe-import-snapshot-tasks",
            "--import-task-ids",
            &task,
            "--query",
            "ImportSnapshotTasks[0].SnapshotTaskDetail.[Status,SnapshotId,StatusMessage]",
            "--output",
            "text",
        ]))?;
        let mut f = out.split_whitespace();
        match (f.next(), f.next()) {
            (Some("completed"), Some(id)) => return Ok(id.to_owned()),
            (Some("deleted" | "deleting"), _) => return Err(format!("import task {task} failed: {out}")),
            _ => std::thread::sleep(Duration::from_secs(10)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_has_required_flags() {
        let a = register_args("n", "snap-1").join(" ");
        for f in ["--architecture arm64", "--boot-mode uefi", "--ena-support", "--virtualization-type hvm", "SnapshotId=snap-1"] {
            assert!(a.contains(f), "{f}");
        }
    }

    #[test]
    fn import_container_names_bucket_and_key() {
        let a = import_args("b-1", "k/x.img").join(" ");
        assert!(a.contains("\"S3Bucket\":\"b-1\"") && a.contains("\"S3Key\":\"k/x.img\""));
    }

    #[test]
    fn bucket_validation_names_value() {
        assert!(check_bucket("my-bucket").is_ok());
        assert!(check_bucket("Bad_Bucket").unwrap_err().contains("Bad_Bucket"));
        assert!(check_bucket("ab").is_err());
    }

    #[test]
    fn via_defaults_by_bucket_and_rejects_mixups() {
        assert_eq!(choose_via(None, false, false), Ok(Via::Coldsnap));
        assert_eq!(choose_via(None, true, false), Ok(Via::S3));
        assert_eq!(choose_via(Some("s3"), true, true), Ok(Via::S3));
        assert_eq!(choose_via(Some("coldsnap"), false, false), Ok(Via::Coldsnap));
        assert!(choose_via(Some("coldsnap"), true, false).unwrap_err().contains("--bucket"));
        assert!(choose_via(Some("ftp"), false, false).unwrap_err().contains("ftp"));
    }

    #[test]
    fn coldsnap_args_put_region_before_subcommand_and_wait() {
        let a = coldsnap_args(Some("us-west-2"), Path::new("/t/q.img"));
        assert_eq!(&a[..3], ["--region", "us-west-2", "upload"]);
        assert!(a.contains(&"--wait".to_owned()) && a.contains(&"--no-progress".to_owned()));
        assert_eq!(a.last().map(String::as_str), Some("/t/q.img"));
        assert_eq!(coldsnap_args(None, Path::new("q.img"))[0], "upload");
    }

    #[test]
    fn snapshot_id_is_found_in_output() {
        assert_eq!(snapshot_id("snap-0123abcd\n"), Some("snap-0123abcd"));
        assert_eq!(snapshot_id("no id"), None);
    }
}
