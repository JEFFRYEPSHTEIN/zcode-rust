use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

const SECS_PER_DAY: u64 = 86_400;
pub const HEATMAP_DAYS: usize = 364; // 52 недели × 7 дней
const TOP_MODELS_LIMIT: usize = 5;
pub const OTHER_MODELS_LABEL: &str = "Другие модели";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageRecord {
    pub timestamp_secs: u64,
    pub task_id: u64,
    pub model: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub duration_secs: u64,
}

impl UsageRecord {
    #[inline]
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DailyPoint {
    /// Дата в формате `YYYY-MM-DD` (UTC).
    pub date: String,
    pub tokens: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DailyModelSeries {
    pub model: String,
    pub total_tokens: u64,
    /// Точки за последние `period_days` дней (от старой даты к сегодняшней).
    pub points: Vec<DailyPoint>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelShare {
    pub model: String,
    pub tokens: u64,
    pub percent: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageReport {
    pub total_tokens: u64,
    pub peak_day_tokens: u64,
    pub longest_session_secs: u64,
    pub current_streak_days: u32,
    pub longest_streak_days: u32,
    pub heatmap_364: Vec<u64>,
    pub daily_by_model: Vec<DailyModelSeries>,
    pub model_shares: Vec<ModelShare>,
}

/// Строит полный отчёт использования токенов на момент `now_secs` (Unix UTC)
/// с окном детализации по моделям за `period_days` (например, 7 или 30 дней).
pub fn compute_usage_report(
    records: &[UsageRecord],
    now_secs: u64,
    period_days: u32,
) -> UsageReport {
    let today_day = now_secs / SECS_PER_DAY;
    let effective_period = period_days.max(1) as u64;

    let mut total_tokens: u64 = 0;
    let mut tokens_by_day: BTreeMap<u64, u64> = BTreeMap::new();
    let mut active_days: BTreeSet<u64> = BTreeSet::new();
    let mut session_duration_by_task: BTreeMap<u64, u64> = BTreeMap::new();
    let mut longest_single_record_secs: u64 = 0;
    let mut tokens_by_model: BTreeMap<String, u64> = BTreeMap::new();

    let period_start_day = today_day.saturating_sub(effective_period - 1);
    let mut period_model_daily: BTreeMap<String, BTreeMap<u64, u64>> = BTreeMap::new();

    for rec in records {
        if rec.timestamp_secs > now_secs {
            continue;
        }

        let rec_tokens = rec.total_tokens();
        let utc_day = rec.timestamp_secs / SECS_PER_DAY;
        let model_name = normalize_model_name(&rec.model);

        total_tokens = total_tokens.saturating_add(rec_tokens);

        let day_entry = tokens_by_day.entry(utc_day).or_insert(0);
        *day_entry = day_entry.saturating_add(rec_tokens);

        if rec_tokens > 0 || rec.duration_secs > 0 {
            active_days.insert(utc_day);
        }

        longest_single_record_secs = longest_single_record_secs.max(rec.duration_secs);
        let task_dur = session_duration_by_task.entry(rec.task_id).or_insert(0);
        *task_dur = task_dur.saturating_add(rec.duration_secs);

        let model_total = tokens_by_model.entry(model_name.clone()).or_insert(0);
        *model_total = model_total.saturating_add(rec_tokens);

        if utc_day >= period_start_day && utc_day <= today_day {
            let per_day = period_model_daily.entry(model_name).or_default();
            let cell = per_day.entry(utc_day).or_insert(0);
            *cell = cell.saturating_add(rec_tokens);
        }
    }

    let peak_day_tokens = tokens_by_day.values().copied().max().unwrap_or(0);
    let longest_session_secs = session_duration_by_task
        .values()
        .copied()
        .max()
        .unwrap_or(0)
        .max(longest_single_record_secs);

    let (current_streak_days, longest_streak_days) = compute_streaks(&active_days, today_day);

    let mut heatmap_364 = Vec::with_capacity(HEATMAP_DAYS);
    let span = (HEATMAP_DAYS - 1) as u64;
    for offset_from_oldest in 0..HEATMAP_DAYS {
        let back = span - (offset_from_oldest as u64);
        if today_day >= back {
            let day_idx = today_day - back;
            heatmap_364.push(tokens_by_day.get(&day_idx).copied().unwrap_or(0));
        } else {
            heatmap_364.push(0);
        }
    }

    let model_shares = build_model_shares(&tokens_by_model, total_tokens);
    let daily_by_model = build_daily_series(&period_model_daily, today_day, effective_period);

    UsageReport {
        total_tokens,
        peak_day_tokens,
        longest_session_secs,
        current_streak_days,
        longest_streak_days,
        heatmap_364,
        daily_by_model,
        model_shares,
    }
}

/// Возвращает список `task_id` для автоархивации.
/// Кортеж входа: `(task_id, last_updated_secs, pinned, already_archived)`.
pub fn select_tasks_to_auto_archive(
    tasks: &[(u64, u64, bool, bool)],
    now_secs: u64,
    retention_days: u32,
) -> Vec<u64> {
    if retention_days == 0 {
        return Vec::new();
    }

    let threshold_secs = (retention_days as u64).saturating_mul(SECS_PER_DAY);
    let mut to_archive = Vec::new();

    for &(task_id, last_updated_secs, pinned, already_archived) in tasks {
        if pinned || already_archived {
            continue;
        }
        if last_updated_secs > now_secs {
            continue;
        }
        let age_secs = now_secs - last_updated_secs;
        if age_secs > threshold_secs {
            to_archive.push(task_id);
        }
    }

    to_archive
}

fn normalize_model_name(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "unknown".to_string()
    } else {
        trimmed.to_string()
    }
}

fn compute_streaks(active_days: &BTreeSet<u64>, today_day: u64) -> (u32, u32) {
    if active_days.is_empty() {
        return (0, 0);
    }

    let mut longest: u32 = 0;
    let mut run: u32 = 0;
    let mut prev_day: Option<u64> = None;

    for &day in active_days {
        match prev_day {
            Some(p) if day == p + 1 => {
                run = run.saturating_add(1);
            }
            _ => {
                run = 1;
            }
        }
        if run > longest {
            longest = run;
        }
        prev_day = Some(day);
    }

    let anchor = if active_days.contains(&today_day) {
        Some(today_day)
    } else if today_day > 0 && active_days.contains(&(today_day - 1)) {
        Some(today_day - 1)
    } else {
        None
    };

    let mut current: u32 = 0;
    if let Some(mut cursor) = anchor {
        loop {
            if active_days.contains(&cursor) {
                current = current.saturating_add(1);
                if cursor == 0 {
                    break;
                }
                cursor -= 1;
            } else {
                break;
            }
        }
    }

    (current, longest)
}

fn build_model_shares(tokens_by_model: &BTreeMap<String, u64>, total_tokens: u64) -> Vec<ModelShare> {
    if tokens_by_model.is_empty() || total_tokens == 0 {
        return Vec::new();
    }

    let mut sorted: Vec<(String, u64)> = tokens_by_model
        .iter()
        .filter(|&(_, &t)| t > 0)
        .map(|(m, &t)| (m.clone(), t))
        .collect();

    sorted.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut shares = Vec::with_capacity(sorted.len().min(TOP_MODELS_LIMIT + 1));

    for (model, tokens) in sorted.iter().take(TOP_MODELS_LIMIT) {
        shares.push(ModelShare {
            model: model.clone(),
            tokens: *tokens,
            percent: round_two_decimals((*tokens as f64 * 100.0) / (total_tokens as f64)),
        });
    }

    if sorted.len() > TOP_MODELS_LIMIT {
        let other_tokens: u64 = sorted[TOP_MODELS_LIMIT..]
            .iter()
            .fold(0u64, |acc, (_, t)| acc.saturating_add(*t));

        if other_tokens > 0 {
            shares.push(ModelShare {
                model: OTHER_MODELS_LABEL.to_string(),
                tokens: other_tokens,
                percent: round_two_decimals((other_tokens as f64 * 100.0) / (total_tokens as f64)),
            });
        }
    }

    shares
}

fn build_daily_series(
    period_model_daily: &BTreeMap<String, BTreeMap<u64, u64>>,
    today_day: u64,
    effective_period: u64,
) -> Vec<DailyModelSeries> {
    if period_model_daily.is_empty() {
        return Vec::new();
    }

    let mut window_days: Vec<(Option<u64>, String)> = Vec::with_capacity(effective_period as usize);
    let span = effective_period - 1;
    for idx in 0..effective_period {
        let back = span - idx;
        if today_day >= back {
            let d = today_day - back;
            window_days.push((Some(d), format_utc_day_iso(d)));
        } else {
            window_days.push((None, "1970-01-01".to_string()));
        }
    }

    let mut series_list: Vec<DailyModelSeries> = period_model_daily
        .iter()
        .map(|(model, day_map)| {
            let mut sum: u64 = 0;
            let mut points = Vec::with_capacity(window_days.len());

            for (maybe_day, date_str) in &window_days {
                let val = maybe_day
                    .and_then(|d| day_map.get(&d).copied())
                    .unwrap_or(0);
                sum = sum.saturating_add(val);
                points.push(DailyPoint {
                    date: date_str.clone(),
                    tokens: val,
                });
            }

            DailyModelSeries {
                model: model.clone(),
                total_tokens: sum,
                points,
            }
        })
        .filter(|s| s.total_tokens > 0)
        .collect();

    series_list.sort_by(|a, b| {
        b.total_tokens
            .cmp(&a.total_tokens)
            .then_with(|| a.model.cmp(&b.model))
    });

    series_list
}

fn round_two_decimals(val: f64) -> f64 {
    (val * 100.0).round() / 100.0
}

/// Перевод номера дня от Unix Epoch (1970-01-01 = 0) в `YYYY-MM-DD` (алгоритм Howard Hinnant).
pub fn format_utc_day_iso(days_since_epoch: u64) -> String {
    let z = (days_since_epoch as i64) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };

    format!("{year:04}-{m:02}-{d:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE_DAY: u64 = 20_811; // 2026-12-24
    const NOW_SECS: u64 = BASE_DAY * SECS_PER_DAY + 43_200;

    fn rec(
        day_offset_back: u64,
        task_id: u64,
        model: &str,
        inp: u64,
        out: u64,
        dur: u64,
    ) -> UsageRecord {
        UsageRecord {
            timestamp_secs: (BASE_DAY - day_offset_back) * SECS_PER_DAY + 3600,
            task_id,
            model: model.to_string(),
            input_tokens: inp,
            output_tokens: out,
            duration_secs: dur,
        }
    }

    #[test]
    fn utc_date_formatting_is_exact() {
        assert_eq!(format_utc_day_iso(0), "1970-01-01");
        assert_eq!(format_utc_day_iso(19_723), "2024-01-01");
        assert_eq!(format_utc_day_iso(19_782), "2024-02-29");
        assert_eq!(format_utc_day_iso(20_811), "2026-12-24");
    }

    #[test]
    fn computes_heatmap_streaks_daily_series_and_top5_donut() {
        let records = vec![
            rec(0, 1, "claude-4-sonnet", 1000, 500, 120),
            rec(0, 1, "claude-4-sonnet", 500, 500, 180),
            rec(1, 2, "gpt-5", 2000, 0, 90),
            rec(2, 3, "deepseek-v3", 1500, 0, 60),
            rec(10, 4, "qwen-coder", 800, 200, 45),
            rec(11, 5, "gemini-2.5-pro", 700, 200, 45),
            rec(12, 6, "llama-4", 400, 100, 45),
            rec(13, 7, "mistral-large", 200, 100, 45),
            rec(363, 8, "claude-4-sonnet", 100, 0, 10),
            rec(364, 9, "claude-4-sonnet", 50, 0, 10),
        ];

        let report = compute_usage_report(&records, NOW_SECS, 7);

        assert_eq!(report.heatmap_364.len(), 364);
        assert_eq!(report.heatmap_364[363], 2500);
        assert_eq!(report.heatmap_364[362], 2000);
        assert_eq!(report.heatmap_364[361], 1500);
        assert_eq!(report.heatmap_364[0], 100);

        assert_eq!(report.total_tokens, 8850);
        assert_eq!(report.peak_day_tokens, 2500);
        assert_eq!(report.longest_session_secs, 300);
        assert_eq!(report.current_streak_days, 3);
        assert_eq!(report.longest_streak_days, 4);

        assert_eq!(report.model_shares.len(), 6);
        assert_eq!(report.model_shares[0].model, "claude-4-sonnet");
        assert_eq!(report.model_shares[0].tokens, 2650);
        assert_eq!(report.model_shares[5].model, OTHER_MODELS_LABEL);
        assert_eq!(report.model_shares[5].tokens, 800);

        assert_eq!(report.daily_by_model.len(), 3);
        assert_eq!(report.daily_by_model[0].model, "claude-4-sonnet");
        assert_eq!(report.daily_by_model[0].points.len(), 7);
        assert_eq!(report.daily_by_model[0].points[6].date, "2026-12-24");
        assert_eq!(report.daily_by_model[0].points[6].tokens, 2500);
    }

    #[test]
    fn streak_survives_when_today_has_no_activity_yet_but_yesterday_did() {
        let records = vec![
            rec(1, 10, "gpt-5", 100, 100, 30),
            rec(2, 11, "gpt-5", 100, 100, 30),
        ];
        let report = compute_usage_report(&records, NOW_SECS, 30);
        assert_eq!(report.current_streak_days, 2);
        assert_eq!(report.longest_streak_days, 2);
        assert_eq!(report.daily_by_model[0].points.len(), 30);
    }

    #[test]
    fn auto_archive_skips_pinned_archived_and_recent_tasks() {
        let retention_days = 14;
        let fifteen_days_ago = NOW_SECS - 15 * SECS_PER_DAY;
        let exact_fourteen_days_ago = NOW_SECS - 14 * SECS_PER_DAY;
        let two_days_ago = NOW_SECS - 2 * SECS_PER_DAY;

        let tasks = vec![
            (101, fifteen_days_ago, false, false),
            (102, fifteen_days_ago, true, false),
            (103, fifteen_days_ago, false, true),
            (104, exact_fourteen_days_ago, false, false),
            (105, two_days_ago, false, false),
            (106, fifteen_days_ago - 1, false, false),
        ];

        let selected = select_tasks_to_auto_archive(&tasks, NOW_SECS, retention_days);
        assert_eq!(selected, vec![101, 106]);

        assert!(select_tasks_to_auto_archive(&tasks, NOW_SECS, 0).is_empty());
    }
}
