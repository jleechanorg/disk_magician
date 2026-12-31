//! Measured live storage capacity used by admission and snapshots.

use std::{io, path::Path, process::Command};

#[derive(Debug)]
pub struct CapacityReport {
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub available_bytes: u64,
    pub percent_used: u8,
    pub mounted_at: String,
    pub filesystem: String,
}

pub(crate) fn read_capacity(root: &Path) -> io::Result<CapacityReport> {
    let output = Command::new("df")
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .args(["-Pk"])
        .arg(root)
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "df -Pk failed: {}",
            output.status
        )));
    }
    parse_df_output(
        std::str::from_utf8(&output.stdout)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
    )
}

fn parse_df_output(output: &str) -> io::Result<CapacityReport> {
    let row = output
        .lines()
        .skip(1)
        .find(|line| !line.trim().is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "df returned no data row"))?;
    let fields: Vec<_> = row.split_whitespace().collect();
    if fields.len() < 6 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid df row"));
    }
    let kib = |index: usize, name: &str| {
        fields[index].parse::<u64>().map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid df {name}: {error}"),
            )
        })
    };
    let bytes = |index: usize, name: &str| {
        kib(index, name)?.checked_mul(1024).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, format!("df {name} overflow"))
        })
    };
    let percent_used = fields[4]
        .strip_suffix('%')
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "df percent missing %"))?
        .parse::<u8>()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(CapacityReport {
        total_bytes: bytes(1, "total")?,
        used_bytes: bytes(2, "used")?,
        available_bytes: bytes(3, "available")?,
        percent_used,
        mounted_at: fields[5..].join(" "),
        filesystem: fields[0].to_owned(),
    })
}
