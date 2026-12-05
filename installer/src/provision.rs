//! `apparition provision`: an App ID with push and a profile for the paired devices, made with an
//! App Store Connect API key, ready for `apparition install --p12 … --profile …`.
//!
//! Runs on a computer. The API key is a team-wide secret (it can revoke certificates and delete
//! apps), so it is read here, used for the requests and dropped; only the profiles are written out.

use std::path::PathBuf;

use apparition_core::asc::{self, Client, Credentials, Kind, Request};
use rootcause::prelude::*;

use crate::{Error, ask_secret, fail, find_device, load_devices};

pub async fn run(args: &[String]) -> Result<(), Error> {
    let usage = || fail("usage: apparition provision --asc-key <AuthKey.p8> --bundle-id <id> --p12 <file> [--extension-id <id>]... [--type adhoc|development] [--no-push] [--device <name or UDID>]... [--key-id <id>] [--issuer <id>] [--out <folder>]");
    let (mut key, mut key_id, mut issuer, mut bundle_id, mut p12) = (None::<PathBuf>, None::<String>, std::env::var("APPARITION_ASC_ISSUER").ok(), None::<String>, None::<PathBuf>);
    let (mut extensions, mut devices, mut out, mut kind, mut push) = (Vec::new(), Vec::new(), PathBuf::from("."), Kind::AdHoc, true);
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        if flag == "--no-push" {
            push = false;
            continue;
        }
        let value = args.next().ok_or_else(usage)?;
        match flag.as_str() {
            "--asc-key" => key = Some(value.into()),
            "--key-id" => key_id = Some(value.clone()),
            "--issuer" => issuer = Some(value.clone()),
            "--bundle-id" => bundle_id = Some(value.clone()),
            "--extension-id" => extensions.push(value.clone()),
            "--p12" => p12 = Some(value.into()),
            "--device" => devices.push(value.clone()),
            "--out" => out = value.into(),
            "--type" => kind = Kind::parse(value).ok_or_else(|| fail("--type is adhoc or development (an App Store profile can't be installed on a device)"))?,
            _ => return Err(usage()),
        }
    }
    let (Some(key), Some(bundle_id), Some(p12)) = (key, bundle_id, p12) else { return Err(usage()) };
    let key_id = key_id
        .or_else(|| std::env::var("APPARITION_ASC_KEY_ID").ok())
        .or_else(|| Credentials::key_id_from_file_name(&key.to_string_lossy()))
        .ok_or_else(|| fail("the key ID isn't in the file name; pass --key-id"))?;
    let issuer_id = issuer.ok_or_else(|| fail("the issuer ID is shown above the keys under Users and Access > Integrations; pass --issuer or set APPARITION_ASC_ISSUER"))?;

    // Devices: the paired ones by name, or a UDID taken as it is.
    let udids: Vec<String> = if devices.is_empty() {
        vec![find_device(None)?.udid]
    } else {
        let paired = load_devices();
        devices
            .iter()
            .map(|wanted| match paired.iter().find(|d| d.udid.eq_ignore_ascii_case(wanted) || d.name.eq_ignore_ascii_case(wanted)) {
                Some(device) => Ok(device.udid.clone()),
                None if wanted.contains('-') || wanted.len() >= 25 => Ok(wanted.clone()),
                None => Err(fail(format!("no paired device called {wanted}"))),
            })
            .collect::<Result<_, Error>>()?
    };

    let password = ask_secret(&format!("Password for {}: ", p12.display()));
    let certificate = asc::certificate_from_p12(&std::fs::read(&p12).context(format!("Can't read {}", p12.display()))?, &password)?;
    drop(password);
    let credentials = Credentials { key_id, issuer_id, p8: std::fs::read(&key).context(format!("Can't read {}", key.display()))? };

    let client = Client::new(credentials)?;
    let request = Request { bundle_id: bundle_id.clone(), extension_ids: extensions, kind, push, udids, certificate };
    let made = asc::provision(&client, &request).await?;

    std::fs::create_dir_all(&out)?;
    let mut files = Vec::new();
    for profile in &made.profiles {
        let path = out.join(format!("{}.mobileprovision", profile.bundle_id));
        std::fs::write(&path, &profile.data)?;
        println!("{} {}{}", if profile.reused { "Kept " } else { "Wrote" }, path.display(), if profile.reused { " (already fit)" } else { "" });
        files.push(path);
    }
    for change in &made.changes {
        println!("  {change}");
    }
    if let Some(environment) = &made.aps_environment {
        println!(
            "Push: aps-environment {environment}. The app's server must send to the {} gateway with topic {bundle_id}, using an APNs key (.p8) from a team member's developer.apple.com > Keys, which the API can't make.",
            kind.apns_environment()
        );
    }
    for warning in &made.warnings {
        println!("Note: {warning}");
    }
    let profiles: String = files.iter().map(|f| format!(" --profile {}", f.display())).collect();
    println!("Install with: apparition install <app.ipa> --p12 {}{profiles}", p12.display());
    Ok(())
}
