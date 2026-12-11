mod logging;

use clap::{ArgAction, ArgGroup, Parser, Subcommand};
use sarusctl::{
    AppDeps, CommandSpec, ExecOptions, FormatOutput, RealContainerRuntime, RealImageServiceOps,
    RealRasterOps, RealUserContext, execute_command_with_options, format_output,
};
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use tracing::{self, Level, span};

use crate::logging::init_tracing;

const SARUSCTL_VERSION: &str = match option_env!("SARUSCTL_VERSION") {
    Some(version) => version,
    None => env!("CARGO_PKG_VERSION"),
};

/// CLI tool for sarus-suite
#[derive(Parser)]
#[command(version = SARUSCTL_VERSION, about)]
struct Args {
    /// Override the Parallax imagestore path from the configuration
    // TODO: This arg would make more sense as a PathBuf, but the
    // corresponding parameter in raster is a String.
    #[arg(long, value_name = "PATH")]
    parallax_imagestore: Option<String>,

    /// Override the HPC imagestore path
    #[arg(long, value_name = "PATH")]
    hpc_image_store: Option<PathBuf>,

    /// Report elapsed times for instrumented operations
    #[arg(long)]
    profile: bool,

    /// Increase logging verbosity (-v, -vv, -vvv)
    #[arg(short, long, action = ArgAction::Count)]
    verbose: u8,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Validate EDF file
    Validate {
        filepath: String,
        #[arg(long, short, value_enum, default_value_t = FormatOutput::Text)]
        output: FormatOutput,
    },
    /// Render EDF file
    Render {
        filepath: String,
        #[arg(long, short, value_enum, default_value_t = FormatOutput::Text)]
        output: FormatOutput,
    },
    /// List HPC store images
    Images {
        /// Show digests
        #[arg(long)]
        digests: bool,
    },
    /// Manage images in HPC stores
    #[command(subcommand)]
    Image(ImageCommand),
    /// Pull into the HPC store, resolve and export to Podman, then migrate to Parallax
    Pull { image: String },
    /// Remove an explicitly tagged image from the HPC and Parallax stores
    Rmi {
        /// Exact local reference (name:tag)
        image: String,
    },
    /// Run container from EDF file
    Run {
        filepath: String,
        container_cmd: Vec<String>,
    },
    /// Log in to a container registry; same syntax of 'podman login'
    #[command(disable_help_flag = true)]
    Login {
        #[arg(
            value_name = "PODMAN_ARGS",
            trailing_var_arg = true,
            allow_hyphen_values = true
        )]
        args: Vec<OsString>,
    },
    /// Log out of a container registry; same syntax of 'podman logout'
    #[command(disable_help_flag = true)]
    Logout {
        #[arg(
            value_name = "PODMAN_ARGS",
            trailing_var_arg = true,
            allow_hyphen_values = true
        )]
        args: Vec<OsString>,
    },
}

#[derive(Subcommand)]
enum ImageCommand {
    /// Copy an image between two HPC stores
    #[command(
        after_help = "Supply at least one of --from-store and --to-store. Both may be supplied.\n\
                      An omitted endpoint uses the HPC store from configuration files.\n\
                      Override that default with the top-level --hpc-image-store option.",
        group(ArgGroup::new("endpoints")
            .args(["from_store", "to_store"])
            .required(true)
            .multiple(true))
    )]
    Copy {
        /// Source image reference
        #[arg(value_name = "SOURCE")]
        source: String,
        /// Destination image reference (defaults to the name and tag derived from the source)
        #[arg(value_name = "DESTINATION")]
        destination: Option<String>,
        /// Source HPC store
        #[arg(long, value_name = "PATH")]
        from_store: Option<PathBuf>,
        /// Destination HPC store
        #[arg(long, value_name = "PATH")]
        to_store: Option<PathBuf>,
        /// Replace an existing destination reference
        #[arg(long)]
        replace: bool,
    },
}

impl From<Command> for CommandSpec {
    fn from(value: Command) -> Self {
        match value {
            Command::Validate { filepath, output } => CommandSpec::Validate { filepath, output },
            Command::Render { filepath, output } => CommandSpec::Render { filepath, output },
            Command::Images { digests } => CommandSpec::Images { digests },
            Command::Image(ImageCommand::Copy {
                source,
                destination,
                from_store,
                to_store,
                replace,
            }) => CommandSpec::ImageCopy {
                source,
                destination,
                from_store,
                to_store,
                replace,
            },
            Command::Pull { image } => CommandSpec::Pull { image },
            Command::Rmi { image } => CommandSpec::Rmi { image },
            Command::Run {
                filepath,
                container_cmd,
            } => CommandSpec::Run {
                filepath,
                container_cmd,
            },
            Command::Login { args } => CommandSpec::Login { args },
            Command::Logout { args } => CommandSpec::Logout { args },
        }
    }
}

// Clap consumes an initial `--` before collecting the remaining arguments.
// Restore the CLI delimiter for the login/logout commands so they can
// forward consistently the arguments to Podman.
fn restore_delimiter_for_auth_commands(command: &mut Command) {
    if let Command::Login { args } | Command::Logout { args } = command
        && std::env::args_os()
            .nth_back(args.len())
            .is_some_and(|arg| arg == "--")
    {
        args.insert(0, OsString::from("--"));
    }
}

fn main() -> ExitCode {
    let mut args = Args::parse();
    restore_delimiter_for_auth_commands(&mut args.command);
    init_tracing(args.verbose, args.profile);
    let _main_span = span!(Level::DEBUG, "main").entered();

    let _init_span = span!(Level::DEBUG, "init").entered();
    let command: CommandSpec = args.command.into();

    let raster = RealRasterOps;
    let runtime = RealContainerRuntime;
    let user = RealUserContext;
    let image_service = RealImageServiceOps;
    let deps = AppDeps {
        raster: &raster,
        runtime: &runtime,
        user: &user,
        image_service: &image_service,
    };
    let options = ExecOptions {
        verbose: args.verbose > 0,
        parallax_imagestore: args.parallax_imagestore,
        hpc_imagestore: args.hpc_image_store,
    };
    drop(_init_span);

    // TODO: Evaluate if it's more elegant to return a Result
    let output_format = command.output_format();
    match execute_command_with_options(command, &deps, options) {
        Ok(output) => {
            let formatted = format_output(output_format, &output);
            if !formatted.stdout.is_empty() {
                println!("{}", formatted.stdout);
            }
            if !formatted.stderr.is_empty() {
                eprintln!("{}", formatted.stderr);
            }
            ExitCode::from(output.return_code as u8)
        }
        Err(err) => {
            eprintln!("{err}");
            ExitCode::from(1)
        }
    }
}
