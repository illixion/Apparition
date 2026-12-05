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
    let usage = || fail("usage: apparition provision --asc-key <AuthKey.p8> --p12 <file> (--ipa <app.ipa> | --bundle-id <id> [--extension-id <id>]...) [--type adhoc|development] [--no-push] [--device <name or UDID>]... [--key-id <id>] [--issuer <id>] [--out <folder>]");
    let (mut key, mut key_id, mut issuer, mut bundle_id, mut p12) = (None::<PathBuf>, None::<String>, std::env::var("APPARITION_ASC_ISSUER").ok(), None::<String>, None::<PathBuf>);
    let (mut extensions, mut devices, mut out, mut kind, mut push, mut ipa) = (Vec::new(), Vec::new(), PathBuf::from("."), None, true, None::<PathBuf>);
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
            "--ipa" => ipa = Some(value.into()),
            "--extension-id" => extensions.push(value.clone()),
            "--p12" => p12 = Some(value.into()),
            "--device" => devices.push(value.clone()),
            "--out" => out = value.into(),
            "--type" => kind = Some(Kind::parse(value).ok_or_else(|| fail("--type is adhoc or development (an App Store profile can't be installed on a device)"))?),
            _ => return Err(usage()),
        }
    }
    // The IPA names the app and every extension, so none is forgotten: an extension without a
    // profile of its own would be signed with the app's and refused at install.
    if let Some(ipa) = &ipa {
        if bundle_id.is_some() || !extensions.is_empty() {
            return Err(fail("give either --ipa or --bundle-id and --extension-id, not both"));
        }
        let inventory = apparition_core::install_plan::inspect(ipa).context(format!("Can't read the app in {}", ipa.display()))?;
        bundle_id = Some(inventory.id.clone());
        for extension in &inventory.extensions {
            extensions.push(extension.id.clone());
            extensions.extend(extension.nested.iter().cloned());
        }
        println!("{} ({}){}", inventory.name, inventory.id, if extensions.is_empty() { String::new() } else { format!(" with {}", extensions.join(", ")) });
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
    println!(
        "Profile type: {}{}",
        made.kind.label(),
        match made.kind {
            Kind::AdHoc => " (Apple Distribution certificate: no JIT or debugger)",
            Kind::Development => " (Apple Development certificate: JIT and debugging work)",
        }
    );
    if let Some(environment) = &made.aps_environment {
        println!();
        println!("Push is on (aps-environment {environment}). For notifications to arrive, the app's server needs:");
        println!("  - the {} APNs gateway{}", made.kind.apns_environment(), match made.kind {
            Kind::AdHoc => " (api.push.apple.com)",
            Kind::Development => " (api.sandbox.push.apple.com)",
        });
        println!("  - the topic {bundle_id}");
        println!("  - an APNs key (.p8) from this team: developer.apple.com > Certificates, Identifiers & Profiles > Keys.");
        println!("    The API can't make one; a key from another team gets every push refused.");
        println!("A device token from a {} build doesn't work on the other gateway: reinstall, and let the app register again.",
            if made.kind == Kind::AdHoc { "development" } else { "ad hoc" });
    }
    for warning in &made.warnings {
        println!("Note: {warning}");
    }
    let profiles: String = files.iter().map(|f| format!(" --profile {}", f.display())).collect();
    let app = ipa.as_ref().map_or("<app.ipa>".to_string(), |p| p.display().to_string());
    println!();
    println!("Install from this computer:  apparition install {app} --p12 {}{profiles}", p12.display());
    println!("Or let Apparition on the device sign it: apparition signing hand-off --p12 {}{profiles}", p12.display());
    println!("  (or copy the .p12 and the profiles to it and import them in Settings > Your Certificates > Certificates & Profiles)");
    Ok(())
}
