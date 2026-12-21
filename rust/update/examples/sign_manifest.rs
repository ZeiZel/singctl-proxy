//! Publisher-side tooling for singctl update manifests.
//!
//! This example is build-time operator tooling and is not part of the shipped
//! singctl executable. It never generates or embeds keys automatically; every
//! key path is supplied explicitly by the publisher.
//!
//! Usage:
//!   cargo run --example sign_manifest -- keygen --private-key /secure/path/singctl-update.key
//!   cargo run --example sign_manifest -- sign --key /secure/path/singctl-update.key \
//!       --manifest manifest.json --out singctl-update-manifest.json
//!   cargo run --example sign_manifest -- verify --public-key <base64> --envelope singctl-update-manifest.json

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use singctl_update::manifest::verify_signed_manifest;
use singctl_update::sign::{
    TrustedKey, generate_signing_key, key_fingerprint, public_key_text, sign_manifest_bytes,
    signing_key_from_text, signing_key_to_text,
};

fn fail(message: impl Into<String>) -> ExitCode {
    eprintln!("error: {}", message.into());
    ExitCode::from(1)
}

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn write_private_file(path: &str, data: &[u8], force: bool) -> Result<(), String> {
    if !force && std::path::Path::new(path).exists() {
        return Err(format!(
            "refusing to overwrite existing file {path}; pass --force to replace it"
        ));
    }
    let mut opts = OpenOptions::new();
    opts.write(true)
        .create(true)
        .truncate(force)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    if !force {
        opts.create_new(true);
    }
    let mut file = opts
        .open(path)
        .map_err(|e| format!("could not create {path}: {e}"))?;
    file.write_all(data)
        .map_err(|e| format!("could not write {path}: {e}"))?;
    file.sync_all()
        .map_err(|e| format!("could not sync {path}: {e}"))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("could not set permissions on {path}: {e}"))?;
    Ok(())
}

fn keygen(args: &[String]) -> Result<(), String> {
    let path = arg_value(args, "--private-key")
        .ok_or_else(|| "keygen requires --private-key <path>".to_string())?;
    let force = has_flag(args, "--force");
    let key = generate_signing_key().map_err(|e| e.0)?;
    let secret = signing_key_to_text(&key);
    write_private_file(&path, format!("{secret}\n").as_bytes(), force)?;
    let public = public_key_text(&key);
    let key_id = key_fingerprint(&key.verifying_key());
    println!("private_key_file={path}");
    println!("public_key_base64={public}");
    println!("key_id={key_id}");
    eprintln!(
        "Keep the private key offline and never commit it. Build singctl with SINGCTL_UPDATE_PUBLIC_KEY={public} to trust releases signed by this key."
    );
    Ok(())
}

fn sign(args: &[String]) -> Result<(), String> {
    let key_path =
        arg_value(args, "--key").ok_or_else(|| "sign requires --key <path>".to_string())?;
    let manifest_path = arg_value(args, "--manifest")
        .ok_or_else(|| "sign requires --manifest <path>".to_string())?;
    let out_path =
        arg_value(args, "--out").ok_or_else(|| "sign requires --out <path>".to_string())?;
    let force = has_flag(args, "--force");
    let key_text = fs::read_to_string(&key_path)
        .map_err(|e| format!("could not read signing key {key_path}: {e}"))?;
    let key = signing_key_from_text(&key_text).map_err(|e| e.0)?;
    let raw = fs::read(&manifest_path)
        .map_err(|e| format!("could not read manifest {manifest_path}: {e}"))?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .map_err(|_| "system clock is before the Unix epoch".to_string())?;
    let envelope = sign_manifest_bytes(&key, &raw, now).map_err(|e| e.0)?;
    let mut encoded = serde_json::to_vec_pretty(&envelope)
        .map_err(|e| format!("could not encode signed manifest: {e}"))?;
    encoded.push(b'\n');
    write_private_file(&out_path, &encoded, force)?;
    println!(
        "signed_manifest={out_path} key_id={} bytes={}",
        envelope.key_id,
        encoded.len()
    );
    Ok(())
}

fn verify(args: &[String]) -> Result<(), String> {
    let public_key = arg_value(args, "--public-key")
        .ok_or_else(|| "verify requires --public-key <base64>".to_string())?;
    let envelope_path = arg_value(args, "--envelope")
        .ok_or_else(|| "verify requires --envelope <path>".to_string())?;
    let key = TrustedKey::from_public_key_text(&public_key).map_err(|e| e.0)?;
    let bytes = fs::read(&envelope_path)
        .map_err(|e| format!("could not read envelope {envelope_path}: {e}"))?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .map_err(|_| "system clock is before the Unix epoch".to_string())?;
    let verified = verify_signed_manifest(&bytes, &key, now).map_err(|e| e.0)?;
    println!(
        "product={} version={} expires_at_unix={} artifacts={} key_id={}",
        verified.manifest.product,
        verified.manifest.version,
        verified.expires_at_unix,
        verified.manifest.artifacts.len(),
        key.fingerprint()
    );
    for artifact in &verified.manifest.artifacts {
        println!(
            "artifact target={}-{}-{} filename={} size={} sha256={}",
            artifact.os,
            artifact.arch,
            artifact.kind,
            artifact.filename,
            artifact.size,
            artifact.sha256
        );
    }
    Ok(())
}

fn usage() {
    println!(
        "Usage:\n  sign_manifest keygen --private-key PATH [--force]\n  sign_manifest sign --key PATH --manifest PATH --out PATH [--force]\n  sign_manifest verify --public-key BASE64 --envelope PATH"
    );
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = args.first().map(String::as_str) else {
        usage();
        return ExitCode::from(2);
    };
    let result = match command {
        "keygen" => keygen(&args[1..]),
        "sign" => sign(&args[1..]),
        "verify" => verify(&args[1..]),
        "-h" | "--help" | "help" => {
            usage();
            Ok(())
        }
        other => Err(format!("unknown command {other:?}")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => fail(err),
    }
}
