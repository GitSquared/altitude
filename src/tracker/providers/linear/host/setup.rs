use std::{error::Error, io, path::Path, time::SystemTime};

use crate::{
    remote::serve::settings::ServeSettings,
    tracker::providers::linear::settings::LinearSettings,
    tracker::{
        Guide, Item, Step, TrackerKind,
        providers::linear::{
            installation::{self, DurableInstallation, InstallEdge, SaveOutcome},
            oauth,
        },
    },
};

use crate::remote::console::{ask, bold, field, has_terminal, paragraph, prose};

pub async fn connect_remote(
    settings: &ServeSettings,
    settings_path: &Path,
    credentials_path: &Path,
) -> Result<(), Box<dyn Error>> {
    let guide = TrackerKind::Linear.guide();
    let Some(linear) = settings.tracker.clone() else {
        print_guide(guide);
        return Err(io::Error::other(format!(
            "{} has no [linear] section; the sample above is what it needs",
            settings_path.display()
        ))
        .into());
    };

    print_report(&linear, settings_path)?;
    if let Some(store) = settings.external_store() {
        let durable = DurableInstallation::open(store)
            .await
            .map_err(io::Error::other)?;
        return connect_durable(&durable, &linear, credentials_path, guide).await;
    }
    match oauth::installed(credentials_path) {
        Some(installed) => replace(&linear, credentials_path, &installed).await,
        None => {
            print_guide(guide);
            if !ask(
                "Press enter to open Linear's install page · it waits up to 15 minutes",
                true,
            )? {
                println!("\nNothing was installed.");
                return Ok(());
            }
            let credentials = oauth::connect(linear, credentials_path)
                .await
                .map_err(io::Error::other)?;
            print_installed(&credentials, credentials_path);
            Ok(())
        }
    }
}

fn print_report(linear: &LinearSettings, settings_path: &Path) -> Result<(), Box<dyn Error>> {
    let callback = linear
        .endpoint("/altitude/linear/oauth/callback")
        .map_err(|error| io::Error::other(format!("serve.toml: {error}")))?;
    let webhook = linear
        .endpoint("/altitude/linear/webhook")
        .map_err(|error| io::Error::other(format!("serve.toml: {error}")))?;

    println!(
        "\n{}",
        bold(&format!(
            "{} · this machine's own app",
            TrackerKind::Linear.label()
        ))
    );
    println!();
    field("settings", settings_path.display());
    field("public URL", &linear.public_url);
    field("webhook port", &linear.listen);
    field("redirect URI", callback);
    field("webhook URL", webhook);

    // Presence only: the values are never printed, not even redacted ones, so
    // this output is safe to paste into a bug report.
    let client = linear.client_secret();
    let webhook_secret = linear.webhook_secret();
    field(
        "secrets",
        format!(
            "client_secret {} · webhook_secret {}",
            present(&client),
            present(&webhook_secret)
        ),
    );

    let mut missing = Vec::new();
    if client.is_err() {
        missing.push(("client_secret", linear.client_secret_env.as_str()));
    }
    if webhook_secret.is_err() {
        missing.push(("webhook_secret", linear.webhook_secret_env.as_str()));
    }
    if missing.is_empty() {
        println!();
        return Ok(());
    }
    let listed = missing
        .iter()
        .map(|(field, variable)| {
            format!(
                "  {field:<16} add it to [linear] in {}, or set {variable}",
                settings_path.display()
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    Err(io::Error::other(format!("Missing from this machine:\n{listed}")).into())
}

async fn replace(
    linear: &LinearSettings,
    credentials_path: &Path,
    installed: &oauth::AppInstalled,
) -> Result<(), Box<dyn Error>> {
    println!("{}", bold("Already installed on this machine:"));
    field("workspace", workspace(&installed.credentials));
    field("on", when(installed.installed_at));
    if !has_terminal() {
        println!("\nRun this from a terminal to replace the credential.");
        return Ok(());
    }
    if !ask("Replace it with a fresh install? [y/N]", false)? {
        return Ok(());
    }
    let credentials = oauth::connect(linear.clone(), credentials_path)
        .await
        .map_err(io::Error::other)?;
    print_installed(&credentials, credentials_path);
    Ok(())
}

async fn connect_durable(
    durable: &DurableInstallation,
    linear: &LinearSettings,
    credentials_path: &Path,
    guide: &Guide,
) -> Result<(), Box<dyn Error>> {
    if let Some(installed) = durable
        .load(&linear.client_id)
        .await
        .map_err(io::Error::other)?
    {
        println!(
            "\n{}",
            bold("Already installed in this remote's durable store:")
        );
        field("workspace", workspace(&installed.credentials));
        if !has_terminal() {
            println!("\nRun this from a terminal to replace the installation.");
            return Ok(());
        }
        if !ask("Replace it with a fresh install? [y/N]", false)? {
            return Ok(());
        }
        let credentials = oauth::connect(linear.clone(), credentials_path)
            .await
            .map_err(io::Error::other)?;
        // Fence the replace against a refresh that landed while the operator was
        // signing in: a stale revision is retried at the current one, never clobbered.
        let mut expected = installed.revision;
        for _ in 0..4 {
            match durable
                .save(
                    &linear.client_id,
                    &credentials,
                    InstallEdge::Match(expected),
                    installation::now_ms(),
                )
                .await
                .map_err(io::Error::other)?
            {
                SaveOutcome::Written { revision } => {
                    print_installed_durable(&credentials, revision);
                    return Ok(());
                }
                SaveOutcome::Stale { current } => expected = current,
                SaveOutcome::AlreadyInstalled => {
                    unreachable!("a fenced replace always finds the row")
                }
            }
        }
        Err("the Linear installation is changing too quickly; try again".into())
    } else if let Some(imported) = oauth::installed(credentials_path) {
        match durable
            .save(
                &linear.client_id,
                &imported.credentials,
                InstallEdge::Insert,
                installation::now_ms(),
            )
            .await
            .map_err(io::Error::other)?
        {
            SaveOutcome::Written { revision } => {
                println!("\n{}", bold("Imported the existing local installation:"));
                field("workspace", workspace(&imported.credentials));
                field(
                    "saved",
                    format!("the [store] database (revision {revision})"),
                );
                println!();
                Ok(())
            }
            SaveOutcome::AlreadyInstalled => {
                println!("\nThe durable store was installed by another invocation.");
                Ok(())
            }
            SaveOutcome::Stale { .. } => unreachable!("an insert is not fenced"),
        }
    } else {
        print_guide(guide);
        if !ask(
            "Press enter to open Linear's install page · it waits up to 15 minutes",
            true,
        )? {
            println!("\nNothing was installed.");
            return Ok(());
        }
        let credentials = oauth::connect(linear.clone(), credentials_path)
            .await
            .map_err(io::Error::other)?;
        match durable
            .save(
                &linear.client_id,
                &credentials,
                InstallEdge::Insert,
                installation::now_ms(),
            )
            .await
            .map_err(io::Error::other)?
        {
            SaveOutcome::Written { revision } => {
                print_installed_durable(&credentials, revision);
                Ok(())
            }
            SaveOutcome::AlreadyInstalled => {
                println!("\nThe durable store was installed by another invocation.");
                Ok(())
            }
            SaveOutcome::Stale { .. } => unreachable!("an insert is not fenced"),
        }
    }
}

fn print_installed_durable(credentials: &oauth::AppCredentials, revision: i64) {
    println!("\n{}", bold("Installed in this remote's durable store:"));
    field("workspace", workspace(credentials));
    field(
        "saved",
        format!("the [store] database (revision {revision})"),
    );
    println!();
    paragraph(
        "Every cold boot reads this same installation. The token refreshes when it is due, \
         under a lock one installation shares, and never on boot alone. The token pair \
         never reaches a worker.",
    );
}

fn print_installed(credentials: &oauth::AppCredentials, credentials_path: &Path) {
    println!("\n{}", bold("Installed:"));
    field("workspace", workspace(credentials));
    field("saved", credentials_path.display());
    println!();
    paragraph(
        "The token refreshes itself while `altitude serve` runs. Start it to receive delegated \
         work, and keep it up with `altitude serve install`.",
    );
}

fn workspace(credentials: &oauth::AppCredentials) -> String {
    if credentials.workspace_name.is_empty() {
        credentials.workspace_id.clone()
    } else {
        credentials.workspace_name.clone()
    }
}

fn when(installed_at: Option<SystemTime>) -> String {
    installed_at
        .map(|time| {
            chrono::DateTime::<chrono::Local>::from(time)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "unknown".to_owned())
}

fn present(secret: &Result<String, String>) -> &'static str {
    if secret.is_ok() { "set" } else { "missing" }
}

fn print_guide(guide: &Guide) {
    println!("\n{}", bold(guide.title));
    for text in guide.intro {
        println!();
        paragraph(text);
    }
    for (index, step) in guide.steps.iter().enumerate() {
        println!();
        print_step(index + 1, step);
    }
    for text in guide.closing {
        println!();
        paragraph(text);
    }
    println!();
}

fn print_step(number: usize, step: &Step) {
    println!("  {} {}", bold(&format!("{number}.")), bold(step.title));
    for item in step.items {
        // The step sits at five spaces, a bullet one stop in, and a detail under
        // a bullet one more. Wrapping follows the same stops so the steps stay a
        // column rather than a run of paragraphs.
        match item {
            Item::Text(text) => prose(text, "     ", "     "),
            Item::Bullet(text) => prose(text, "     • ", "       "),
            Item::Detail(text) => prose(text, "       ◦ ", "         "),
            Item::Code(line) => println!("       {line}"),
        }
    }
}
