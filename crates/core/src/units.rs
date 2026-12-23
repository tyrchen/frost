use std::time::Duration;

use crate::error::{FrostError, Result};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;
const GIB: u64 = 1024 * MIB;
const TIB: u64 = 1024 * GIB;

/// Parse a human-friendly byte size string such as `20MiB`, `650GiB`, `50G`, `1.5TiB`, or `4096`.
pub fn parse_bytes(input: &str) -> Result<u64> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(FrostError::InvalidUnit {
            input: input.to_string(),
            reason: "empty size".to_string(),
        });
    }

    let split_idx = trimmed
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(trimmed.len());
    let (num_str, unit_str) = trimmed.split_at(split_idx);
    let value: f64 = num_str.parse().map_err(|_| FrostError::InvalidUnit {
        input: input.to_string(),
        reason: "invalid numeric prefix".to_string(),
    })?;
    if !value.is_finite() || value < 0.0 {
        return Err(FrostError::InvalidUnit {
            input: input.to_string(),
            reason: "size must be a non-negative finite number".to_string(),
        });
    }

    let mult: f64 = match unit_str.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1.0,
        "k" | "kb" | "kib" => KIB as f64,
        "m" | "mb" | "mib" => MIB as f64,
        "g" | "gb" | "gib" => GIB as f64,
        "t" | "tb" | "tib" => TIB as f64,
        other => {
            return Err(FrostError::InvalidUnit {
                input: input.to_string(),
                reason: format!("unknown byte unit '{other}'"),
            });
        }
    };

    Ok((value * mult).round() as u64)
}

/// Format bytes into a concise IEC string (e.g. `14.2 GiB`).
pub fn format_bytes(bytes: u64) -> String {
    if bytes >= TIB {
        format!("{:.2} TiB", bytes as f64 / TIB as f64)
    } else if bytes >= GIB {
        format!("{:.2} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

/// Parse a human-friendly duration string such as `30m`, `72h`, `14d`, `2w`.
pub fn parse_duration(input: &str) -> Result<Duration> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(FrostError::InvalidUnit {
            input: input.to_string(),
            reason: "empty duration".to_string(),
        });
    }

    let split_idx = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(trimmed.len());
    let (num_str, unit_str) = trimmed.split_at(split_idx);
    let value: u64 = num_str.parse().map_err(|_| FrostError::InvalidUnit {
        input: input.to_string(),
        reason: "invalid integer duration".to_string(),
    })?;

    let secs = match unit_str.trim().to_ascii_lowercase().as_str() {
        "s" | "sec" | "secs" => value,
        "m" | "min" | "mins" => value.saturating_mul(60),
        "h" | "hr" | "hrs" => value.saturating_mul(3600),
        "d" | "day" | "days" => value.saturating_mul(86_400),
        "w" | "wk" | "wks" => value.saturating_mul(7 * 86_400),
        other => {
            return Err(FrostError::InvalidUnit {
                input: input.to_string(),
                reason: format!("unknown duration unit '{other}'"),
            });
        }
    };

    Ok(Duration::from_secs(secs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bytes_and_durations() {
        assert_eq!(parse_bytes("20MiB").ok(), Some(20 * 1024 * 1024));
        assert_eq!(parse_bytes("650G").ok(), Some(650 * 1024 * 1024 * 1024));
        assert_eq!(parse_bytes("1.5GiB").ok(), Some(1_610_612_736));
        assert!(parse_bytes("abc").is_err());

        assert_eq!(
            parse_duration("14d").ok(),
            Some(Duration::from_secs(14 * 86_400))
        );
        assert_eq!(
            parse_duration("72h").ok(),
            Some(Duration::from_secs(72 * 3600))
        );
        assert_eq!(parse_duration("30m").ok(), Some(Duration::from_secs(1800)));
        assert!(parse_duration("10x").is_err());
    }
}
