// SPDX-License-Identifier: MIT
use std::{borrow::Cow, fs::OpenOptions, io::Read, path::Path, process::ExitCode};

use apple_nvram::{mtd, nvram_parse, window::WriteWindow, VarType};

#[derive(Debug)]
#[allow(dead_code)]
enum Error {
    Open(String, std::io::Error),
    Parse,
    SectionTooBig,
    ApplyError(std::io::Error),
    MissingPartitionName,
    InvalidVariableName,
    MissingValue,
    VariableNotFound,
    UnknownPartition,
    InvalidHex,
}

impl From<apple_nvram::Error> for Error {
    fn from(e: apple_nvram::Error) -> Self {
        match e {
            apple_nvram::Error::ParseError => Error::Parse,
            apple_nvram::Error::SectionTooBig => Error::SectionTooBig,
            apple_nvram::Error::ApplyError(e) => Error::ApplyError(e),
        }
    }
}

type Result<T> = std::result::Result<T, Error>;

fn main() -> ExitCode {
    match real_main() {
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{:?}", e);
            ExitCode::FAILURE
        }
    }
}

enum Op {
    Read(Option<Vec<(VarType, String)>>),
    Write(Vec<(VarType, String, Vec<u8>)>),
    Delete(Vec<(VarType, String)>),
}

fn real_main() -> Result<()> {
    let matches = clap::command!()
        .subcommand_required(true)
        .arg(clap::arg!(-d --device [DEVICE] "Path to the nvram device."))
        .subcommand(
            clap::Command::new("read")
                .about("Read nvram variables")
                .arg(clap::Arg::new("variable").num_args(1..)),
        )
        .subcommand(
            clap::Command::new("delete")
                .about("Delete nvram variables")
                .arg(clap::Arg::new("variable").required(true).num_args(1..)),
        )
        .subcommand(
            clap::Command::new("write")
                .about("Write nvram variables")
                .arg(
                    clap::Arg::new("variable=value")
                        .required(true)
                        .num_args(1..),
                ),
        )
        .get_matches();

    // Parse and validate all arguments before opening the NVRAM device or
    // unlocking the boot NOR write window.
    let op = match matches.subcommand() {
        Some(("read", args)) => {
            let vars = match args.get_many::<String>("variable") {
                Some(vars) => Some(
                    vars.map(|v| parse_var_key(v))
                        .collect::<Result<Vec<_>>>()?,
                ),
                None => None,
            };
            Op::Read(vars)
        }
        Some(("write", args)) => {
            let mut entries = Vec::new();
            for var in args.get_many::<String>("variable=value").unwrap_or_default() {
                let (key, value) = var.split_once('=').ok_or(Error::MissingValue)?;
                let (typ, name) = parse_var_key(key)?;
                entries.push((typ, name, read_var(value)?));
            }
            Op::Write(entries)
        }
        Some(("delete", args)) => {
            let entries = args
                .get_many::<String>("variable")
                .unwrap_or_default()
                .map(|v| parse_var_key(v))
                .collect::<Result<Vec<_>>>()?;
            Op::Delete(entries)
        }
        _ => unreachable!("clap enforces subcommand_required"),
    };

    let default_name = "/dev/mtd/by-name/nvram".to_owned();
    let device = matches.get_one::<String>("device").unwrap_or(&default_name);
    let writing = matches!(op, Op::Write(_) | Op::Delete(_));
    // Reads open the device read-only, so they work while the boot NOR is
    // read-only and cannot change it.
    let mut file = if writing {
        mtd::open_rw(Path::new(device))
    } else {
        OpenOptions::new().read(true).open(device)
    }
    .map_err(|e| Error::Open(device.clone(), e))?;
    // Writers hold the NOR open for writing from before the read until the
    // change is applied; readers never open it.
    let _window = if writing {
        Some(WriteWindow::open(&file).map_err(Error::ApplyError)?)
    } else {
        None
    };
    let data = if matches!(op, Op::Read(_)) {
        apple_nvram::read_active_image(&mut file)
    } else {
        let mut buf = Vec::new();
        file.read_to_end(&mut buf).map(|_| buf)
    }
    .map_err(|e| Error::Open(device.clone(), e))?;
    let mut nv = nvram_parse(&data)?;
    // Before a write: a damaged record is not carried over to the next bank, so
    // it cannot be named afterwards. What is written or deleted now is repaired.
    let given: Vec<String> = match &op {
        Op::Read(_) => Vec::new(),
        Op::Write(vars) => vars.iter().map(|(t, n, _)| format!("{t}:{n}")).collect(),
        Op::Delete(vars) => vars.iter().map(|(t, n)| format!("{t}:{n}")).collect(),
    };
    for name in nv.active_part_mut().damaged() {
        if !given.contains(&name) {
            eprintln!(
                "warning: {name} is damaged: its value does not match its checksum, \
                 it counts as not set"
            );
        }
    }
    match op {
        Op::Read(Some(vars)) => {
            let active = nv.active_part_mut();
            for (typ, name) in vars {
                let v = active
                    .get_variable(name.as_bytes(), typ)
                    .ok_or(Error::VariableNotFound)?;
                println!("{}", v);
            }
        }
        Op::Read(None) => {
            let active = nv.active_part_mut();
            for var in active.variables() {
                println!("{}", var);
            }
        }
        Op::Write(entries) => {
            nv.prepare_for_write();
            let active = nv.active_part_mut();
            for (typ, name, value) in entries {
                active.insert_variable(name.as_bytes(), Cow::Owned(value), typ);
            }
            nv.apply(&mut file)?;
        }
        Op::Delete(entries) => {
            nv.prepare_for_write();
            let active = nv.active_part_mut();
            for (typ, name) in entries {
                active.remove_variable(name.as_bytes(), typ);
            }
            nv.apply(&mut file)?;
        }
    }
    Ok(())
}

fn parse_var_key(spec: &str) -> Result<(VarType, String)> {
    let (part, name) = spec.split_once(':').ok_or(Error::MissingPartitionName)?;
    let typ = part_by_name(part)?;
    if name.is_empty() || name.bytes().any(|b| b == 0 || b == b'=') {
        return Err(Error::InvalidVariableName);
    }
    Ok((typ, name.to_owned()))
}

fn part_by_name(name: &str) -> Result<VarType> {
    match name {
        "common" => Ok(VarType::Common),
        "system" => Ok(VarType::System),
        _ => Err(Error::UnknownPartition),
    }
}

fn read_var(val: &str) -> Result<Vec<u8>> {
    let val = val.as_bytes();
    let mut ret = Vec::new();
    let mut i = 0;
    while i < val.len() {
        if val[i] == b'%' {
            let hex = val.get(i + 1..i + 3).ok_or(Error::InvalidHex)?;
            if !hex.iter().all(|b| b.is_ascii_hexdigit()) {
                return Err(Error::InvalidHex);
            }
            let hex = std::str::from_utf8(hex).map_err(|_| Error::InvalidHex)?;
            ret.push(u8::from_str_radix(hex, 16).map_err(|_| Error::InvalidHex)?);
            i += 3;
        } else {
            ret.push(val[i]);
            i += 1;
        }
    }
    Ok(ret)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_var_decodes_percent_escapes() {
        assert_eq!(read_var("%01").unwrap(), vec![1]);
        assert_eq!(read_var("ab%2fc").unwrap(), b"ab/c".to_vec());
        assert_eq!(read_var("").unwrap(), Vec::<u8>::new());
    }

    #[test]
    fn read_var_rejects_bad_escapes() {
        for bad in ["%", "%0", "%zz", "a%", "%+1", "%+f", "%-1"] {
            assert!(matches!(read_var(bad), Err(Error::InvalidHex)), "{bad}");
        }
    }

    #[test]
    fn partitions_by_name() {
        assert!(matches!(part_by_name("system"), Ok(VarType::System)));
        assert!(matches!(part_by_name("common"), Ok(VarType::Common)));
        assert!(matches!(part_by_name("other"), Err(Error::UnknownPartition)));
    }

    #[test]
    fn parse_var_key_validates_partition_and_name() {
        let (typ, name) = parse_var_key("system:StartupMute").unwrap();
        assert!(matches!(typ, VarType::System));
        assert_eq!(name, "StartupMute");

        assert!(matches!(
            parse_var_key("no-colon"),
            Err(Error::MissingPartitionName)
        ));
        assert!(matches!(
            parse_var_key("bogus:foo"),
            Err(Error::UnknownPartition)
        ));
        for bad in ["common:", "common:a\0b", "common:a=b"] {
            assert!(
                matches!(parse_var_key(bad), Err(Error::InvalidVariableName)),
                "{bad:?}"
            );
        }
    }
}
