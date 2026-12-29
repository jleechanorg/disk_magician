//! Minimal validation for preserving the existing canonical ledger during state commits.

use serde::Serialize;
use serde_json::Value;

pub(crate) const LEDGER_PATH: &str = "ledger/topdown-5g.json";
pub(crate) const MAX_LEDGER_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, Serialize)]
pub struct FloorSample {
    pub commit: String,
    pub captured_at: String,
    pub disk_used_kb: u64,
}

pub fn qualifying_sample(ledger: &Value, commit: &str, days: u32) -> Option<FloorSample> {
    if !complete_and_balanced(ledger) {
        return None;
    }
    let captured_at = ledger.get("captured_at")?.as_str()?.to_owned();
    let _captured_epoch = captured_in_window(&captured_at, days)?;
    let disk_used_kb = ledger.get("disk_used_kb")?.as_u64()?;
    let scope_root = ledger
        .get("scope")
        .and_then(|scope| scope.get("root"))
        .and_then(Value::as_str);
    let ledger_root = ledger.get("root").and_then(Value::as_str);
    if scope_root
        .zip(ledger_root)
        .is_some_and(|(scope, top)| scope != top)
    {
        return None;
    }
    let root = scope_root.or(ledger_root)?;
    let scope_hostname = ledger
        .get("scope")
        .and_then(|scope| scope.get("hostname"))
        .and_then(Value::as_str);
    let ledger_hostname = ledger.get("hostname").and_then(Value::as_str);
    if scope_hostname
        .zip(ledger_hostname)
        .is_some_and(|(scope, top)| scope != top)
    {
        return None;
    }
    let hostname = scope_hostname.or(ledger_hostname)?;
    if !root.starts_with('/') || hostname.is_empty() {
        return None;
    }
    Some(FloorSample {
        commit: commit.to_owned(),
        captured_at,
        disk_used_kb,
    })
}

fn captured_in_window(captured_at: &str, days: u32) -> Option<i64> {
    let epoch = parse_utc(captured_at)?;
    (0..=i64::from(days) * 86_400)
        .contains(&unix_now().checked_sub(epoch)?)
        .then_some(epoch)
}

fn complete_and_balanced(ledger: &Value) -> bool {
    if ledger.get("schema_version").and_then(Value::as_u64) != Some(2)
        || ledger.get("mode").and_then(Value::as_str) != Some("complete")
        || ledger.get("canonical").and_then(Value::as_bool) == Some(false)
        || ledger.get("publication_kind").and_then(Value::as_str) == Some("partial")
        || !ledger
            .get("opaque_intrinsic_gates")
            .and_then(Value::as_array)
            .is_some_and(|gates| gates.is_empty())
        || !ledger
            .get("frontier_unfinished")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
    {
        return false;
    }

    let envelope = match ledger.get("coverage_envelope").and_then(Value::as_object) {
        Some(envelope) => envelope,
        None => return false,
    };
    let reachable = envelope
        .get("reachable_top_level_roots")
        .and_then(Value::as_u64);
    let measured = envelope
        .get("measured_top_level_roots")
        .and_then(Value::as_u64);
    if envelope.get("complete").and_then(Value::as_bool) != Some(true)
        || envelope.get("fda_preflight_status").and_then(Value::as_str) != Some("granted")
        || envelope
            .get("fda_user_preflight_status")
            .and_then(Value::as_str)
            != Some("granted")
        || reachable.is_none()
        || reachable != measured
        || envelope
            .get("unfinished_top_level_roots")
            .and_then(Value::as_u64)
            != Some(0)
    {
        return false;
    }

    let equation = match ledger.get("accounting_equation").and_then(Value::as_object) {
        Some(equation) => equation,
        None => return false,
    };
    if equation.get("displayed_balanced").and_then(Value::as_bool) != Some(true)
        || equation
            .get("display_ledger_valid")
            .and_then(Value::as_bool)
            != Some(true)
    {
        return false;
    }
    let keys = [
        "data_used_kb",
        "displayed_buckets_kb",
        "oversize_indivisible_files_kb",
        "sub_granularity_tail_kb",
        "purgeable_kb",
        "residual_kb",
    ];
    let values: Option<Vec<i128>> = keys
        .iter()
        .map(|key| equation.get(*key).and_then(Value::as_i64).map(i128::from))
        .collect();
    let values = match values {
        Some(values) if values.iter().all(|v| *v >= 0) => values,
        _ => return false,
    };
    let clone_shared = equation
        .get("clone_shared_kb")
        .or_else(|| equation.get("clone_shared_adjustment_kb"))
        .and_then(Value::as_i64)
        .map(i128::from);
    let clone_shared = match clone_shared {
        Some(value) if value <= 0 => value,
        _ => return false,
    };
    let used = match ledger.get("disk_used_kb").and_then(Value::as_i64) {
        Some(value) if value >= 0 => i128::from(value),
        _ => return false,
    };
    if values[0] != used || values[0] != values[1..].iter().sum::<i128>() + clone_shared {
        return false;
    }
    if bucket_sum(ledger, "granularity_buckets", "buckets") != Some(values[1])
        || bucket_sum(
            ledger,
            "oversize_indivisible_files",
            "oversize_indivisible_files",
        ) != Some(values[2])
    {
        return false;
    }
    small_directory_leaves(ledger)
}

fn bucket_sum(ledger: &Value, primary_key: &str, fallback_key: &str) -> Option<i128> {
    let rows = ledger
        .get(primary_key)
        .or_else(|| ledger.get(fallback_key))?
        .as_array()?;
    rows.iter().try_fold(0_i128, |sum, row| {
        let measured = row.get("measured_kb")?.as_u64()?;
        sum.checked_add(i128::from(measured))
    })
}

fn small_directory_leaves(ledger: &Value) -> bool {
    let buckets = match ledger
        .get("granularity_buckets")
        .or_else(|| ledger.get("buckets"))
        .and_then(Value::as_array)
    {
        Some(buckets) => buckets,
        None => return false,
    };
    for bucket in buckets {
        let kind = bucket.get("kind").and_then(Value::as_str).unwrap_or("dir");
        if kind == "direct_allocation_segment" {
            return false;
        }
        if kind != "file" {
            let bytes = bucket
                .get("apparent_bytes")
                .and_then(Value::as_u64)
                .or_else(|| {
                    bucket
                        .get("measured_kb")
                        .and_then(Value::as_u64)
                        .and_then(|kb| kb.checked_mul(1024))
                });
            if bytes.is_none_or(|bytes| bytes >= 100 * 1024 * 1024) {
                return false;
            }
        }
    }
    true
}

pub(crate) fn parse_utc(value: &str) -> Option<i64> {
    let bytes = value.as_bytes();
    if bytes.len() != 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
        || bytes[19] != b'Z'
    {
        return None;
    }
    let year = digits(bytes, 0, 4)?;
    let month = digits(bytes, 5, 7)?;
    let day = digits(bytes, 8, 10)?;
    let hour = digits(bytes, 11, 13)?;
    let minute = digits(bytes, 14, 16)?;
    let second = digits(bytes, 17, 19)?;
    let days = days_from_civil(year, month, day)?;
    if year == 0 || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    days.checked_mul(86_400)?
        .checked_add(i64::from(hour * 3600 + minute * 60 + second))
}

fn digits(bytes: &[u8], start: usize, end: usize) -> Option<u32> {
    let mut value = 0_u32;
    for byte in bytes.get(start..end)? {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value
            .checked_mul(10)?
            .checked_add(u32::from(*byte - b'0'))?;
    }
    Some(value)
}

fn days_from_civil(year: u32, month: u32, day: u32) -> Option<i64> {
    if !(1..=12).contains(&month) {
        return None;
    }
    let month_days = match month {
        2 if is_leap(year) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    };
    if day == 0 || day > month_days {
        return None;
    }
    let mut y = i64::from(year);
    if month <= 2 {
        y -= 1;
    }
    let era = y.div_euclid(400);
    let year_of_era = y - era * 400;
    let adjusted_month = i64::from(month) + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * adjusted_month + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    Some(era * 146_097 + day_of_era - 719_468)
}
fn is_leap(year: u32) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}
pub(crate) fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs().min(i64::MAX as u64) as i64)
}
