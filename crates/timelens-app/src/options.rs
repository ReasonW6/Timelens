//! Command-line options of `Timelens.exe`.

use std::{env, path::PathBuf};

use anyhow::{Context, Result, bail};

use crate::{collector_task, local_config};

#[derive(Default)]
pub(crate) struct Options {
    pub(crate) recover: bool,
    pub(crate) shutdown: bool,
    pub(crate) uninstall_data: bool,
    pub(crate) background: bool,
    pub(crate) handshake_once: bool,
    pub(crate) snapshot_once: bool,
    pub(crate) pipe_name: Option<String>,
    pub(crate) data_directory: Option<PathBuf>,
    pub(crate) collector_task: Option<String>,
    pub(crate) initial_data_location: Option<PathBuf>,
}

impl Options {
    pub(crate) fn parse(arguments: impl IntoIterator<Item = std::ffi::OsString>) -> Result<Self> {
        let mut options = Self::default();
        let mut arguments = arguments.into_iter();
        while let Some(argument) = arguments.next() {
            match argument.to_string_lossy().as_ref() {
                "--recover" => options.recover = true,
                "--shutdown" => options.shutdown = true,
                "--uninstall-data" => options.uninstall_data = true,
                "--background" => options.background = true,
                "--handshake-once" => options.handshake_once = true,
                "--snapshot-once" => options.snapshot_once = true,
                "--pipe-name" => {
                    options.pipe_name = Some(
                        arguments
                            .next()
                            .context("--pipe-name requires a value")?
                            .to_string_lossy()
                            .into_owned(),
                    );
                }
                "--data-dir" => {
                    options.data_directory = Some(PathBuf::from(
                        arguments.next().context("--data-dir requires a value")?,
                    ));
                }
                "--set-data-location" => {
                    options.initial_data_location = Some(PathBuf::from(
                        arguments
                            .next()
                            .context("--set-data-location requires a value")?,
                    ));
                }
                "--collector-task" => {
                    let task = arguments
                        .next()
                        .context("--collector-task requires a value")?
                        .to_string_lossy()
                        .into_owned();
                    if !collector_task::valid_task_path(&task) {
                        bail!("--collector-task must name a Timelens collector task");
                    }
                    options.collector_task = Some(task);
                }
                unknown => bail!("unknown argument: {unknown}"),
            }
        }
        Ok(options)
    }

    pub(crate) fn data_directory(&self) -> Result<PathBuf> {
        local_config::resolve(&self.control_directory()?)
    }

    /// The scheduled task that runs this core's collector. A custom dataset or pipe
    /// has no known task unless one is named; starting the regular collector would
    /// feed it into the wrong dataset.
    pub(crate) fn collector_task(&self) -> Option<String> {
        if self.collector_task.is_some() {
            return self.collector_task.clone();
        }
        if self.data_directory.is_some()
            || self.pipe_name.is_some()
            || env::var_os("TIMELENS_DATA_DIR").is_some()
        {
            return None;
        }
        Some(collector_task::DEFAULT_TASK.to_owned())
    }

    pub(crate) fn control_directory(&self) -> Result<PathBuf> {
        if let Some(path) = &self.data_directory {
            return Ok(path.clone());
        }
        if let Some(path) = env::var_os("TIMELENS_DATA_DIR") {
            return Ok(PathBuf::from(path));
        }
        local_config::control_directory()
    }
}
