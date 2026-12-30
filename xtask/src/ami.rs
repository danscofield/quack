//! `cargo xtask ami`: upload the disk image to S3, import it as a snapshot, and register
//! an arm64 UEFI AMI (Requirements 12.3, 12.7).
use crate::cli::{Opts, capture, run, workspace_root};
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

fn aws(region: Option<&str>) -> Command {
    let mut c = Command::new("aws");
    if let Some(r) = region {
        c.args(["--region", r]);
    }
    c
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

/// Runs the upload, import and registration; returns the AMI id.
///
/// # Errors
/// Returns a message on invalid options or any AWS CLI failure.
pub fn ami(args: Vec<String>) -> Result<String, String> {
    let opts = Opts::parse(args, &["bucket", "image", "name", "region", "key"])?;
    let bucket = opts.require("bucket")?;
    check_bucket(bucket)?;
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
    let key = opts.get("key").map_or_else(
        || format!("quack/{}", image.file_name().map_or("quack.img".into(), |f| f.to_string_lossy())),
        str::to_owned,
    );

    run(aws(region).args(["s3", "cp"]).arg(&image).arg(format!("s3://{bucket}/{key}")))?;
    let task = capture(aws(region).args(import_args(bucket, &key)))?;
    println!("import task {task}");
    let snapshot = loop {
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
            (Some("completed"), Some(id)) => break id.to_owned(),
            (Some("deleted" | "deleting"), _) => return Err(format!("import task {task} failed: {out}")),
            _ => std::thread::sleep(Duration::from_secs(10)),
        }
    };
    let id = capture(aws(region).args(register_args(name, &snapshot)))?;
    println!("registered {id}");
    Ok(id)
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
}
