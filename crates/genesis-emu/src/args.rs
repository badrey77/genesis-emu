//! Command-line options.

use std::path::PathBuf;

pub(crate) const USAGE: &str = "\
Usage: genesis [ROM or DIRECTORY] [options]
       genesis ROM --trace FRAMES [--wav out.wav] [--region J|U|E]   (headless)

Without a ROM, a list of the ROMs in the directory opens.

Options:
  --scale N         window size, in multiples of 320x224
  --region J|U|E    console region (default: from the ROM header; E is PAL)
  --debug           print the CPU registers every second
  --diag-dump       write VDP diagnostic pictures regularly
  --config PATH     use this configuration file
  --write-config    write a configuration file with the defaults, then exit";

#[derive(Debug, Default, PartialEq)]
pub(crate) struct Args {
    /// ROM file or directory.
    pub(crate) path: Option<String>,
    pub(crate) scale: Option<u32>,
    pub(crate) region: Option<String>,
    pub(crate) debug: bool,
    pub(crate) diag_dump: bool,
    /// Frames to run headless.
    pub(crate) trace: Option<u64>,
    pub(crate) wav: Option<String>,
    pub(crate) config: Option<PathBuf>,
    pub(crate) write_config: bool,
    pub(crate) help: bool,
    pub(crate) unknown: Vec<String>,
}

/// `args` leaves out the program name. The first use of an option counts, and
/// a number that cannot be read means the default.
pub(crate) fn parse(args: &[String]) -> Result<Args, String> {
    let mut out = Args::default();
    let mut rest = args.iter().peekable();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--scale" => {
                let n = rest.next_if(|s| s.parse::<u32>().is_ok());
                out.scale = out.scale.or(n.and_then(|s| s.parse().ok()).filter(|&n| n > 0));
            }
            "--trace" => {
                let n = rest.next_if(|s| s.parse::<u64>().is_ok());
                out.trace = out.trace.or(Some(n.and_then(|s| s.parse().ok()).unwrap_or(10)));
            }
            "--region" => {
                let code = rest.next().cloned().unwrap_or_default();
                out.region.get_or_insert(code);
            }
            "--wav" => if let Some(path) = rest.next() {
                out.wav.get_or_insert(path.clone());
            },
            "--config" => {
                let path = rest.next().ok_or("--config: missing file name")?;
                out.config.get_or_insert(path.into());
            }
            "--debug" => out.debug = true,
            "--diag-dump" => out.diag_dump = true,
            "--write-config" => out.write_config = true,
            "--help" | "-h" => out.help = true,
            _ if arg.starts_with("--") => out.unknown.push(arg.clone()),
            _ => { out.path.get_or_insert(arg.clone()); }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Args {
        parse(&line.split_whitespace().map(String::from).collect::<Vec<_>>()).unwrap()
    }

    #[test]
    fn existing_command_lines() {
        assert_eq!(args(""), Args::default());
        assert_eq!(args("a.md --scale 3 --region e --debug --diag-dump"), Args {
            path: Some("a.md".into()), scale: Some(3), region: Some("e".into()),
            debug: true, diag_dump: true, ..Args::default()
        });
        assert_eq!(args("a.md --trace 600 --wav out.wav"), Args {
            path: Some("a.md".into()), trace: Some(600), wav: Some("out.wav".into()),
            ..Args::default()
        });
    }

    #[test]
    fn options_may_come_first_and_values_are_not_the_rom() {
        let a = args("--scale 3 --config c.toml roms");
        assert_eq!((a.path.as_deref(), a.scale), (Some("roms"), Some(3)));
        assert_eq!(a.config, Some("c.toml".into()));
    }

    #[test]
    fn bad_and_missing_values() {
        assert_eq!(args("a.md --scale x").scale, None);
        assert_eq!(args("a.md --scale 0").scale, None);
        assert_eq!(args("a.md --trace --wav w").trace, Some(10));
        assert_eq!(args("a.md --region").region, Some(String::new()));
        assert_eq!(args("a.md --what").unknown, ["--what"]);
        assert!(parse(&["--config".into()]).is_err());
    }
}
