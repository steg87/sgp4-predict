//! `sgp4-predict gs add|remove|list` — manage the config file's ground stations.

use std::{io::BufRead as _, path::Path};

use super::{confirm, echo, prompt, prompt_f64};
use crate::{
    cli::{GsAddArgs, GsCommand, GsListArgs, GsRemoveArgs},
    config::{self, Config, GroundStation, Location},
    output,
};

pub fn run(command: GsCommand, config_path: Option<&Path>) -> anyhow::Result<()> {
    // Only `add` may bring a config file into existence.
    let missing = match command {
        GsCommand::Add(_) => config::Missing::Create,
        GsCommand::Remove(_) | GsCommand::List(_) => config::Missing::Reject,
    };
    let (config, path) = config::open_for_edit(config_path, missing)?;

    match command {
        GsCommand::Add(args) => add(config, &path, args),
        GsCommand::Remove(args) => remove(config, &path, args),
        GsCommand::List(args) => list(&config, &path, args),
    }
}

fn add(mut config: Config, path: &Path, args: GsAddArgs) -> anyhow::Result<()> {
    let existed = path.is_file();
    let stdin = std::io::stdin();
    let mut lines = stdin.lock().lines();

    let id = match args.id {
        Some(id) => {
            echo("Ground station id", &id);
            id
        }
        None => prompt(&mut lines, "Ground station id")?,
    };
    anyhow::ensure!(!id.is_empty(), "ground station id cannot be empty");
    anyhow::ensure!(
        args.force || !config.groundstations.contains_key(&id),
        "ground station '{id}' already exists; pass --force to replace it, or pick another id"
    );

    let location = Location {
        latitude: prompt_f64(&mut lines, "Latitude (degrees)", None)?,
        longitude: prompt_f64(&mut lines, "Longitude (degrees)", None)?,
        altitude: prompt_f64(&mut lines, "Altitude (metres)", Some(0.0))?,
    };
    // Reject a bad location before it reaches the file, not on next lookup.
    location.validate()?;

    // Nothing prompts for a mask, so a replaced station keeps its hand-edited one.
    let horizon_mask = config
        .groundstations
        .remove(&id)
        .map(|old| old.horizon_mask)
        .unwrap_or_default();
    config.groundstations.insert(
        id.clone(),
        GroundStation {
            location,
            horizon_mask,
        },
    );
    config.save(path)?;

    if !existed {
        eprintln!("created {}", path.display());
    }
    eprintln!("added ground station '{id}' to {}", path.display());
    Ok(())
}

fn remove(mut config: Config, path: &Path, args: GsRemoveArgs) -> anyhow::Result<()> {
    // find(), not groundstation(): removal must not require valid coordinates,
    // or a hand-edited bad entry could only be deleted by editing the YAML.
    let station = config.find(&args.id)?;

    if !args.force {
        eprintln!("{}", describe(&args.id, station));
        if !confirm(&format!("Remove ground station '{}'?", args.id))? {
            eprintln!("aborted; nothing was changed");
            return Ok(());
        }
    }

    config.groundstations.remove(&args.id);
    config.save(path)?;

    eprintln!(
        "removed ground station '{}' from {}",
        args.id,
        path.display()
    );
    Ok(())
}

fn list(config: &Config, path: &Path, args: GsListArgs) -> anyhow::Result<()> {
    let stdout = std::io::stdout();
    output::write_ground_stations(
        stdout.lock(),
        args.format,
        config
            .groundstations
            .iter()
            .map(|(id, station)| (id.as_str(), station)),
    )?;

    // An empty table on a machine with no config looks like "you have no
    // stations" when the file simply is not there yet. Say which it is.
    if config.groundstations.is_empty() && !path.is_file() {
        eprintln!(
            "no config at {}; add a ground station with `sgp4-predict gs add`",
            path.display()
        );
    }
    Ok(())
}

fn describe(id: &str, station: &GroundStation) -> String {
    format!(
        "{id}: latitude {}, longitude {}, altitude {} m",
        station.location.latitude, station.location.longitude, station.location.altitude
    )
}
