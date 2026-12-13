//! Phase 4 upcoming / countdown logic: pure, self-contained, no I/O.
//!
//! Covers the "قادم قريبًا" surface end to end on the logic side:
//! - countdown items (next episode / movie release) with Arabic
//!   day/hour labels, computed from a caller-supplied `now_unix`
//!   and timezone offset (no clock or tz database in here, so every
//!   function is deterministic and unit-testable);
//! - calendar grouping of those items by local day;
//! - TMDB series-status strings mapped to Arabic labels, including
//!   season/series finale detection;
//! - notify-on-release decisions: which items are due, dedupe ids
//!   so an episode/movie notifies once, and followed-actor matches;
//! - AniList seasonal anime: GraphQL request builder + tolerant
//!   response parser (season/year, titles, next-airing episode).
//!
//! Dates are plain Gregorian `YYYY-MM-DD` strings (TMDB `air_date` /
//! `release_date` shape). An item may also carry an exact
//! `release_unix` (AniList `airingAt`); when present it wins over
//! the date's local start-of-day. The caller owns fetching,
//! persistence and actually posting notifications — this module
//! only decides. Nothing here logs or touches secrets.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

pub const SECS_PER_DAY: i64 = 86_400;

// ---------------------------------------------------------------------
// Civil date math (proleptic Gregorian, no chrono dependency)
// ---------------------------------------------------------------------

/// A Gregorian calendar date. Field order makes derived `Ord`
/// chronological.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CivilDate {
    pub year: i32,
    pub month: u32,
    pub day: u32,
}

fn is_leap(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

impl CivilDate {
    pub fn new(year: i32, month: u32, day: u32) -> Option<Self> {
        if (1..=12).contains(&month) && day >= 1 && day <= days_in_month(year, month) {
            Some(Self { year, month, day })
        } else {
            None
        }
    }

    /// Parse TMDB-style `YYYY-MM-DD` (a trailing time part after
    /// `T`/space is tolerated and ignored). Empty/invalid -> None.
    pub fn parse(text: &str) -> Option<Self> {
        let date_part = text.trim().split(['T', ' ']).next()?;
        let mut parts = date_part.split('-');
        let year: i32 = parts.next()?.parse().ok()?;
        let month: u32 = parts.next()?.parse().ok()?;
        let day: u32 = parts.next()?.parse().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Self::new(year, month, day)
    }

    pub fn to_string_iso(&self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }

    /// Days since 1970-01-01 (Howard Hinnant's days-from-civil).
    pub fn to_days(&self) -> i64 {
        let y = if self.month <= 2 {
            self.year as i64 - 1
        } else {
            self.year as i64
        };
        let era = y.div_euclid(400);
        let yoe = y - era * 400; // [0, 399]
        let mp = if self.month > 2 {
            self.month as i64 - 3
        } else {
            self.month as i64 + 9
        }; // Mar=0 .. Feb=11
        let doy = (153 * mp + 2) / 5 + self.day as i64 - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }

    pub fn from_days(days: i64) -> Self {
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097; // [0, 146096]
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153; // Mar=0 .. Feb=11
        let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
        let year = if month <= 2 { y + 1 } else { y } as i32;
        Self { year, month, day }
    }

    pub fn add_days(&self, days: i64) -> Self {
        Self::from_days(self.to_days() + days)
    }

    /// Signed calendar days from `self` to `other` (other - self).
    pub fn days_until(&self, other: CivilDate) -> i64 {
        other.to_days() - self.to_days()
    }

    /// 0 = Sunday .. 6 = Saturday.
    pub fn weekday(&self) -> u32 {
        // 1970-01-01 (day 0) was a Thursday (= 4 with Sunday = 0).
        (self.to_days() + 4).rem_euclid(7) as u32
    }

    pub fn weekday_ar(&self) -> &'static str {
        WEEKDAYS_AR[self.weekday() as usize]
    }

    pub fn month_ar(&self) -> &'static str {
        MONTHS_AR[(self.month.clamp(1, 12) - 1) as usize]
    }

    /// "الجمعة 18 ديسمبر 2026"
    pub fn format_ar(&self) -> String {
        format!(
            "{} {} {} {}",
            self.weekday_ar(),
            self.day,
            self.month_ar(),
            self.year
        )
    }

    /// Unix seconds of local start-of-day for a fixed tz offset
    /// (e.g. Saudi Arabia = +3h = 10_800).
    pub fn start_of_day_unix(&self, tz_offset_secs: i64) -> i64 {
        self.to_days() * SECS_PER_DAY - tz_offset_secs
    }
}

pub const WEEKDAYS_AR: [&str; 7] = [
    "الأحد",
    "الاثنين",
    "الثلاثاء",
    "الأربعاء",
    "الخميس",
    "الجمعة",
    "السبت",
];

pub const MONTHS_AR: [&str; 12] = [
    "يناير",
    "فبراير",
    "مارس",
    "أبريل",
    "مايو",
    "يونيو",
    "يوليو",
    "أغسطس",
    "سبتمبر",
    "أكتوبر",
    "نوفمبر",
    "ديسمبر",
];

/// Local calendar date containing `unix` at a fixed tz offset.
pub fn civil_date_at(unix: i64, tz_offset_secs: i64) -> CivilDate {
    CivilDate::from_days((unix + tz_offset_secs).div_euclid(SECS_PER_DAY))
}

/// "اليوم" / "غدًا" / "أمس" / weekday name within the coming week /
/// full Arabic date otherwise.
pub fn relative_day_label(date: CivilDate, today: CivilDate) -> String {
    match today.days_until(date) {
        0 => "اليوم".into(),
        1 => "غدًا".into(),
        -1 => "أمس".into(),
        2..=6 => date.weekday_ar().into(),
        _ => date.format_ar(),
    }
}

// ---------------------------------------------------------------------
// Arabic counted nouns ("بعد 3 أيام", "قبل ساعتين", ...)
// ---------------------------------------------------------------------

/// Arabic noun forms for a counted unit, in the genitive phrasing
/// used after بعد/قبل: (1, 2, 3-10, 11-99).
#[derive(Debug, Clone, Copy)]
pub struct ArabicUnit {
    pub one: &'static str,
    pub two: &'static str,
    pub few: &'static str,
    pub many: &'static str,
}

pub const UNIT_DAY: ArabicUnit = ArabicUnit {
    one: "يوم",
    two: "يومين",
    few: "أيام",
    many: "يومًا",
};
pub const UNIT_HOUR: ArabicUnit = ArabicUnit {
    one: "ساعة",
    two: "ساعتين",
    few: "ساعات",
    many: "ساعةً",
};
pub const UNIT_MINUTE: ArabicUnit = ArabicUnit {
    one: "دقيقة",
    two: "دقيقتين",
    few: "دقائق",
    many: "دقيقةً",
};

/// "يوم" / "يومين" / "3 أيام" / "11 يومًا" / "100 يوم".
/// `n` is expected positive; non-positive yields the singular.
pub fn arabic_count(n: i64, unit: ArabicUnit) -> String {
    match n {
        i64::MIN..=1 => unit.one.to_string(),
        2 => unit.two.to_string(),
        3..=10 => format!("{n} {}", unit.few),
        _ if (11..=99).contains(&(n % 100)) => format!("{n} {}", unit.many),
        _ => format!("{n} {}", unit.one),
    }
}

// ---------------------------------------------------------------------
// Countdown items
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    Episode,
    Movie,
}

impl ItemKind {
    pub fn label_ar(&self) -> &'static str {
        match self {
            ItemKind::Episode => "حلقة",
            ItemKind::Movie => "فيلم",
        }
    }
}

/// One upcoming thing: a series' next episode or a movie release.
/// Build with [`CountdownItem::episode`] / [`CountdownItem::movie`]
/// and the `with_*` setters; all fields stay public for the UI layer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CountdownItem {
    /// Stable per-item id (UI key), e.g. "tmdb:1399:s2e5".
    pub id: String,
    /// Title id shared across episodes, e.g. "tmdb:1399" / "tt…".
    /// Followed-title matching and dedupe ids key off this.
    pub title_id: String,
    pub kind: ItemKind,
    pub title: String,
    /// Episode name / extra line; empty when unknown.
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub season: Option<u32>,
    #[serde(default)]
    pub episode: Option<u32>,
    /// `YYYY-MM-DD` air/release date; empty when only
    /// `release_unix` is known.
    #[serde(default)]
    pub date: String,
    /// Exact release instant when known (AniList `airingAt`).
    /// Wins over `date` for countdown/notify timing.
    #[serde(default)]
    pub release_unix: Option<i64>,
    #[serde(default)]
    pub poster: Option<String>,
    /// This is the season/series finale episode.
    #[serde(default)]
    pub is_finale: bool,
    /// The title itself is followed (library / continue-watching).
    #[serde(default)]
    pub followed: bool,
    /// TMDB person ids of cast, for followed-actor notifications.
    #[serde(default)]
    pub person_ids: Vec<i64>,
}

impl CountdownItem {
    pub fn episode(
        title_id: impl Into<String>,
        title: impl Into<String>,
        season: u32,
        episode: u32,
        date: impl Into<String>,
    ) -> Self {
        let title_id = title_id.into();
        Self {
            id: format!("{title_id}:s{season}e{episode}"),
            title_id,
            kind: ItemKind::Episode,
            title: title.into(),
            detail: String::new(),
            season: Some(season),
            episode: Some(episode),
            date: date.into(),
            release_unix: None,
            poster: None,
            is_finale: false,
            followed: false,
            person_ids: Vec::new(),
        }
    }

    pub fn movie(
        title_id: impl Into<String>,
        title: impl Into<String>,
        date: impl Into<String>,
    ) -> Self {
        let title_id = title_id.into();
        Self {
            id: format!("{title_id}:movie"),
            title_id,
            kind: ItemKind::Movie,
            title: title.into(),
            detail: String::new(),
            season: None,
            episode: None,
            date: date.into(),
            release_unix: None,
            poster: None,
            is_finale: false,
            followed: false,
            person_ids: Vec::new(),
        }
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = detail.into();
        self
    }
    pub fn with_poster(mut self, poster: Option<String>) -> Self {
        self.poster = poster.filter(|p| !p.trim().is_empty());
        self
    }
    pub fn with_release_unix(mut self, release_unix: Option<i64>) -> Self {
        self.release_unix = release_unix;
        self
    }
    pub fn with_finale(mut self, is_finale: bool) -> Self {
        self.is_finale = is_finale;
        self
    }
    pub fn with_followed(mut self, followed: bool) -> Self {
        self.followed = followed;
        self
    }
    pub fn with_person_ids(mut self, person_ids: Vec<i64>) -> Self {
        self.person_ids = person_ids;
        self
    }

    /// "الموسم 2 • الحلقة 5" (finale adds "• الحلقة الختامية");
    /// empty for movies / unknown numbering.
    pub fn episode_label_ar(&self) -> String {
        match (self.season, self.episode) {
            (Some(s), Some(e)) => {
                let base = format!("الموسم {s} • الحلقة {e}");
                if self.is_finale {
                    format!("{base} • الحلقة الختامية")
                } else {
                    base
                }
            }
            _ if self.is_finale => "الحلقة الختامية".into(),
            _ => String::new(),
        }
    }

    /// Release instant: exact `release_unix` if set, else local
    /// start-of-day of `date`. None when neither is usable.
    pub fn effective_unix(&self, tz_offset_secs: i64) -> Option<i64> {
        if let Some(unix) = self.release_unix {
            return Some(unix);
        }
        CivilDate::parse(&self.date).map(|d| d.start_of_day_unix(tz_offset_secs))
    }

    /// Local calendar day this item lands on (exact instant wins).
    pub fn local_date(&self, tz_offset_secs: i64) -> Option<CivilDate> {
        if let Some(unix) = self.release_unix {
            return Some(civil_date_at(unix, tz_offset_secs));
        }
        CivilDate::parse(&self.date)
    }

    /// Notify-once identity. Deliberately excludes the date for
    /// numbered episodes and movies, so a rescheduled date after
    /// notifying does not re-notify; unnumbered episodes fall back
    /// to their date.
    pub fn dedupe_id(&self) -> String {
        match self.kind {
            ItemKind::Movie => format!("movie:{}", self.title_id),
            ItemKind::Episode => match (self.season, self.episode) {
                (Some(s), Some(e)) => format!("ep:{}:s{s}e{e}", self.title_id),
                _ => format!("ep:{}:{}", self.title_id, self.date),
            },
        }
    }
}

// ---------------------------------------------------------------------
// Countdown computation + Arabic labels
// ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CountdownState {
    /// Release instant reached/passed.
    Released,
    /// Later today.
    Today,
    Tomorrow,
    /// Two or more calendar days out.
    Upcoming,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Countdown {
    pub state: CountdownState,
    /// Calendar days from local today to the item's local day
    /// (negative once its day has passed).
    pub calendar_days: i64,
    /// Signed seconds to the release instant (negative = released).
    pub seconds_remaining: i64,
    /// Whole days/hours/minutes of the remaining duration
    /// (all zero once released; hours/minutes are remainders).
    pub days: i64,
    pub hours: i64,
    pub minutes: i64,
    /// Full label: "اليوم • بعد 5 ساعات", "غدًا", "بعد 12 يومًا",
    /// "صدرت الحلقة أمس", ...
    pub label_ar: String,
    /// Chip-sized label: "اليوم", "غدًا", "بعد 3 أيام", "صدر".
    pub short_label_ar: String,
}

/// Countdown for one item at `now_unix`. None when the item has no
/// usable date/instant (caller hides it rather than inventing one).
pub fn countdown(item: &CountdownItem, now_unix: i64, tz_offset_secs: i64) -> Option<Countdown> {
    let release = item.effective_unix(tz_offset_secs)?;
    let today = civil_date_at(now_unix, tz_offset_secs);
    let item_day = item.local_date(tz_offset_secs)?;
    let calendar_days = today.days_until(item_day);
    let seconds_remaining = release - now_unix;

    let state = if seconds_remaining <= 0 {
        CountdownState::Released
    } else if calendar_days <= 0 {
        CountdownState::Today
    } else if calendar_days == 1 {
        CountdownState::Tomorrow
    } else {
        CountdownState::Upcoming
    };

    let remaining = seconds_remaining.max(0);
    let days = remaining / SECS_PER_DAY;
    let hours = (remaining % SECS_PER_DAY) / 3600;
    let minutes = (remaining % 3600) / 60;

    // Sub-day remainder phrasing: "بعد 5 ساعات" / "بعد 40 دقيقة" /
    // "بعد أقل من دقيقة".
    let sub_day = |secs: i64| -> String {
        if secs >= 3600 {
            // Round up so "بعد ساعة" never understates the wait.
            format!("بعد {}", arabic_count((secs + 3599) / 3600, UNIT_HOUR))
        } else if secs >= 60 {
            format!("بعد {}", arabic_count((secs + 59) / 60, UNIT_MINUTE))
        } else {
            "بعد أقل من دقيقة".into()
        }
    };

    let released_verb = match item.kind {
        ItemKind::Episode => "صدرت الحلقة",
        ItemKind::Movie => "صدر الفيلم",
    };

    let (label_ar, short_label_ar) = match state {
        CountdownState::Released => {
            let label = match calendar_days {
                0 => format!("{released_verb} اليوم"),
                -1 => format!("{released_verb} أمس"),
                d if d < -1 => format!("{released_verb} قبل {}", arabic_count(-d, UNIT_DAY)),
                // Exact instant passed but local day is still ahead
                // (tz edge): it is out, say so plainly.
                _ => released_verb.to_string(),
            };
            (label, "صدر".into())
        }
        CountdownState::Today => (
            format!("اليوم • {}", sub_day(seconds_remaining)),
            "اليوم".into(),
        ),
        CountdownState::Tomorrow => {
            if seconds_remaining < SECS_PER_DAY {
                (
                    format!("غدًا • {}", sub_day(seconds_remaining)),
                    "غدًا".into(),
                )
            } else {
                ("غدًا".into(), "غدًا".into())
            }
        }
        CountdownState::Upcoming => {
            let label = format!("بعد {}", arabic_count(calendar_days, UNIT_DAY));
            (label.clone(), label)
        }
    };

    Some(Countdown {
        state,
        calendar_days,
        seconds_remaining,
        days,
        hours,
        minutes,
        label_ar,
        short_label_ar,
    })
}

/// Sort by release instant ascending (dateless items last), then
/// title — the order countdown rows and the calendar want.
pub fn sort_upcoming(items: &mut [CountdownItem], tz_offset_secs: i64) {
    items.sort_by(|a, b| {
        let ka = a.effective_unix(tz_offset_secs).unwrap_or(i64::MAX);
        let kb = b.effective_unix(tz_offset_secs).unwrap_or(i64::MAX);
        ka.cmp(&kb).then_with(|| a.title.cmp(&b.title))
    });
}

// ---------------------------------------------------------------------
// Calendar grouping by local day
// ---------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DayGroup {
    pub date: CivilDate,
    /// "اليوم • الأحد 13 ديسمبر" / "غدًا • الاثنين 14 ديسمبر" /
    /// "الجمعة 18 ديسمبر 2026" for farther days.
    pub label_ar: String,
    pub is_today: bool,
    /// Calendar days from today (negative for past groups).
    pub calendar_days: i64,
    pub items: Vec<CountdownItem>,
}

/// Group items into ascending local-day buckets. Items with no
/// usable date are dropped. Released items (release instant
/// reached) are dropped unless `include_released` — pass true for
/// a calendar that also shows what just came out.
pub fn group_by_day(
    items: &[CountdownItem],
    now_unix: i64,
    tz_offset_secs: i64,
    include_released: bool,
) -> Vec<DayGroup> {
    let today = civil_date_at(now_unix, tz_offset_secs);
    let mut sorted: Vec<CountdownItem> = items
        .iter()
        .filter(|item| match item.effective_unix(tz_offset_secs) {
            Some(release) => include_released || release > now_unix,
            None => false,
        })
        .cloned()
        .collect();
    sort_upcoming(&mut sorted, tz_offset_secs);

    let mut groups: Vec<DayGroup> = Vec::new();
    for item in sorted {
        let Some(date) = item.local_date(tz_offset_secs) else {
            continue;
        };
        if let Some(group) = groups.last_mut().filter(|g: &&mut DayGroup| g.date == date) {
            group.items.push(item);
            continue;
        }
        let calendar_days = today.days_until(date);
        let label_ar = match calendar_days {
            0 | 1 | -1 => format!(
                "{} • {} {} {}",
                relative_day_label(date, today),
                date.weekday_ar(),
                date.day,
                date.month_ar()
            ),
            2..=6 => format!("{} {} {}", date.weekday_ar(), date.day, date.month_ar()),
            _ => date.format_ar(),
        };
        groups.push(DayGroup {
            date,
            label_ar,
            is_today: calendar_days == 0,
            calendar_days,
            items: vec![item],
        });
    }
    groups
}

// ---------------------------------------------------------------------
// TMDB series status -> Arabic
// ---------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeriesStatus {
    Returning,
    Ended,
    Canceled,
    InProduction,
    PostProduction,
    Planned,
    Rumored,
    Pilot,
    Released,
    /// Next episode is the season/series finale. Not a TMDB status
    /// string — derived via `with_finale` / `episode_type_is_finale`.
    Finale,
    /// Unrecognised TMDB string, kept verbatim for display.
    Unknown(String),
}

impl SeriesStatus {
    /// Map a TMDB `status` string (TV or movie vocabulary,
    /// case/space tolerant). Empty -> Unknown("").
    pub fn from_tmdb(status: &str) -> Self {
        match status.trim().to_ascii_lowercase().as_str() {
            "returning series" | "returning" => SeriesStatus::Returning,
            "ended" => SeriesStatus::Ended,
            "canceled" | "cancelled" => SeriesStatus::Canceled,
            "in production" => SeriesStatus::InProduction,
            "post production" => SeriesStatus::PostProduction,
            "planned" => SeriesStatus::Planned,
            "rumored" => SeriesStatus::Rumored,
            "pilot" => SeriesStatus::Pilot,
            "released" => SeriesStatus::Released,
            _ => SeriesStatus::Unknown(status.trim().to_string()),
        }
    }

    /// Promote a still-running series to Finale when its next
    /// episode is the last one. Ended/canceled keep their label —
    /// a finale already aired is not "upcoming".
    pub fn with_finale(self, next_is_finale: bool) -> Self {
        if next_is_finale
            && matches!(
                self,
                SeriesStatus::Returning
                    | SeriesStatus::InProduction
                    | SeriesStatus::PostProduction
                    | SeriesStatus::Planned
            )
        {
            SeriesStatus::Finale
        } else {
            self
        }
    }

    /// Arabic label; wording matches player.rs `arabic_status`.
    pub fn label_ar(&self) -> String {
        match self {
            SeriesStatus::Returning => "مسلسل مستمر".into(),
            SeriesStatus::Ended => "انتهى".into(),
            SeriesStatus::Canceled => "أُلغي".into(),
            SeriesStatus::InProduction => "قيد الإنتاج".into(),
            SeriesStatus::PostProduction => "ما بعد الإنتاج".into(),
            SeriesStatus::Planned => "مخطط له".into(),
            SeriesStatus::Rumored => "غير مؤكد".into(),
            SeriesStatus::Pilot => "حلقة تجريبية".into(),
            SeriesStatus::Released => "صدر".into(),
            SeriesStatus::Finale => "الحلقة الختامية قادمة".into(),
            SeriesStatus::Unknown(raw) if raw.is_empty() => "غير معروف".into(),
            SeriesStatus::Unknown(raw) => raw.clone(),
        }
    }

    /// More episodes can still come.
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            SeriesStatus::Returning
                | SeriesStatus::InProduction
                | SeriesStatus::PostProduction
                | SeriesStatus::Planned
                | SeriesStatus::Pilot
                | SeriesStatus::Finale
        )
    }

    /// No more episodes will come.
    pub fn is_finished(&self) -> bool {
        matches!(self, SeriesStatus::Ended | SeriesStatus::Canceled)
    }
}

/// One-call label: TMDB status + whether the next episode is a finale.
pub fn series_status_label_ar(tmdb_status: &str, next_is_finale: bool) -> String {
    SeriesStatus::from_tmdb(tmdb_status)
        .with_finale(next_is_finale)
        .label_ar()
}

/// TMDB episode `episode_type`: "finale" marks a season/series
/// finale ("mid_season" etc. do not).
pub fn episode_type_is_finale(episode_type: &str) -> bool {
    episode_type.trim().eq_ignore_ascii_case("finale")
}

/// Finale by numbering: episode is the season's last known episode.
pub fn is_season_finale(episode_number: u32, season_episode_count: u32) -> bool {
    season_episode_count > 0 && episode_number >= season_episode_count
}

// ---------------------------------------------------------------------
// Notify-on-release decisions
// ---------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NotifyPrefs {
    pub enabled: bool,
    pub notify_episodes: bool,
    pub notify_movies: bool,
    /// Notify this many seconds before release (0 = on release).
    pub lead_secs: i64,
    /// Stop notifying once the release is older than this, so
    /// opening the app after a week away does not spam stale
    /// alerts. Default 7 days.
    pub grace_secs: i64,
    /// TMDB person ids the user follows; a release whose cast
    /// intersects this set notifies even if the title is not in
    /// the library.
    #[serde(default)]
    pub followed_person_ids: HashSet<i64>,
    /// Title ids followed explicitly (in addition to items whose
    /// `followed` flag is set).
    #[serde(default)]
    pub followed_title_ids: HashSet<String>,
}

impl Default for NotifyPrefs {
    fn default() -> Self {
        Self {
            enabled: true,
            notify_episodes: true,
            notify_movies: true,
            lead_secs: 0,
            grace_secs: 7 * SECS_PER_DAY,
            followed_person_ids: HashSet::new(),
            followed_title_ids: HashSet::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotifyReason {
    /// Title is in the library / explicitly followed.
    FollowedTitle,
    /// A followed actor is in the cast.
    FollowedActor,
    Both,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReleaseNotification {
    /// Persist this after posting; pass the set back next run.
    pub dedupe_id: String,
    pub item_id: String,
    pub title_id: String,
    pub kind: ItemKind,
    pub title: String,
    /// Ready-to-post Arabic body, e.g.
    /// "صدرت حلقة جديدة من «X» — الموسم 2 • الحلقة 5".
    pub body_ar: String,
    pub release_unix: i64,
    pub reason: NotifyReason,
    /// Followed person ids found in the cast (may be empty).
    pub matched_person_ids: Vec<i64>,
    pub is_finale: bool,
}

fn notify_eligibility(
    item: &CountdownItem,
    prefs: &NotifyPrefs,
) -> Option<(NotifyReason, Vec<i64>)> {
    if !prefs.enabled {
        return None;
    }
    match item.kind {
        ItemKind::Episode if !prefs.notify_episodes => return None,
        ItemKind::Movie if !prefs.notify_movies => return None,
        _ => {}
    }
    let title_followed = item.followed || prefs.followed_title_ids.contains(&item.title_id);
    let matched: Vec<i64> = item
        .person_ids
        .iter()
        .copied()
        .filter(|id| prefs.followed_person_ids.contains(id))
        .collect();
    let reason = match (title_followed, !matched.is_empty()) {
        (true, true) => NotifyReason::Both,
        (true, false) => NotifyReason::FollowedTitle,
        (false, true) => NotifyReason::FollowedActor,
        (false, false) => return None,
    };
    Some((reason, matched))
}

fn notification_body(item: &CountdownItem, now_unix: i64, tz_offset_secs: i64) -> String {
    let release = item.effective_unix(tz_offset_secs).unwrap_or(now_unix);
    let ep = item.episode_label_ar();
    let ep_suffix = if ep.is_empty() {
        String::new()
    } else {
        format!(" — {ep}")
    };
    if release <= now_unix {
        match item.kind {
            ItemKind::Episode => format!("صدرت حلقة جديدة من «{}»{ep_suffix}", item.title),
            ItemKind::Movie => format!("صدر فيلم «{}»", item.title),
        }
    } else {
        // Advance (lead-time) alert: reuse the countdown phrasing.
        let when = countdown(item, now_unix, tz_offset_secs)
            .map(|c| c.label_ar)
            .unwrap_or_default();
        match item.kind {
            ItemKind::Episode => {
                format!("حلقة جديدة من «{}»{ep_suffix} • {when}", item.title)
            }
            ItemKind::Movie => format!("فيلم «{}» • {when}", item.title),
        }
    }
}

/// Decide which releases to notify about right now.
///
/// An item is due when it is eligible (kind enabled, title followed
/// or a followed actor in cast), `release - lead_secs <= now <=
/// release + grace_secs`, and its dedupe id is neither in
/// `already_notified` nor repeated within this batch. Result is
/// sorted by release instant, then title. The caller posts these
/// and persists their dedupe ids (see [`prune_notified`]).
pub fn due_notifications(
    items: &[CountdownItem],
    prefs: &NotifyPrefs,
    already_notified: &HashSet<String>,
    now_unix: i64,
    tz_offset_secs: i64,
) -> Vec<ReleaseNotification> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut due: Vec<ReleaseNotification> = Vec::new();
    for item in items {
        let Some((reason, matched)) = notify_eligibility(item, prefs) else {
            continue;
        };
        let Some(release) = item.effective_unix(tz_offset_secs) else {
            continue;
        };
        if now_unix < release - prefs.lead_secs.max(0)
            || now_unix > release + prefs.grace_secs.max(0)
        {
            continue;
        }
        let dedupe_id = item.dedupe_id();
        if already_notified.contains(&dedupe_id) || !seen.insert(dedupe_id.clone()) {
            continue;
        }
        let mut body_ar = notification_body(item, now_unix, tz_offset_secs);
        if reason == NotifyReason::FollowedActor {
            body_ar.push_str(" • بمشاركة ممثل تتابعه");
        }
        due.push(ReleaseNotification {
            dedupe_id,
            item_id: item.id.clone(),
            title_id: item.title_id.clone(),
            kind: item.kind,
            title: item.title.clone(),
            body_ar,
            release_unix: release,
            reason,
            matched_person_ids: matched,
            is_finale: item.is_finale,
        });
    }
    due.sort_by(|a, b| {
        a.release_unix
            .cmp(&b.release_unix)
            .then_with(|| a.title.cmp(&b.title))
    });
    due
}

/// Earliest future instant at which a notification becomes due
/// (for scheduling a wakeup/alarm); None when nothing is pending.
pub fn next_wakeup_unix(
    items: &[CountdownItem],
    prefs: &NotifyPrefs,
    already_notified: &HashSet<String>,
    now_unix: i64,
    tz_offset_secs: i64,
) -> Option<i64> {
    items
        .iter()
        .filter(|item| notify_eligibility(item, prefs).is_some())
        .filter(|item| !already_notified.contains(&item.dedupe_id()))
        .filter_map(|item| item.effective_unix(tz_offset_secs))
        .map(|release| release - prefs.lead_secs.max(0))
        .filter(|due_at| *due_at > now_unix)
        .min()
}

/// Drop persisted dedupe ids older than `max_age_secs` so the
/// notified-set store does not grow forever. Input maps
/// dedupe_id -> unix time it was notified.
pub fn prune_notified(
    notified: &HashMap<String, i64>,
    now_unix: i64,
    max_age_secs: i64,
) -> HashMap<String, i64> {
    notified
        .iter()
        .filter(|(_, at)| now_unix - **at <= max_age_secs)
        .map(|(id, at)| (id.clone(), *at))
        .collect()
}

// ---------------------------------------------------------------------
// AniList seasonal anime (GraphQL builder + parser)
// ---------------------------------------------------------------------

pub const ANILIST_GRAPHQL_URL: &str = "https://graphql.anilist.co";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnimeSeason {
    Winter,
    Spring,
    Summer,
    Fall,
}

impl AnimeSeason {
    pub fn as_graphql(&self) -> &'static str {
        match self {
            AnimeSeason::Winter => "WINTER",
            AnimeSeason::Spring => "SPRING",
            AnimeSeason::Summer => "SUMMER",
            AnimeSeason::Fall => "FALL",
        }
    }

    pub fn from_graphql(text: &str) -> Option<Self> {
        match text.trim().to_ascii_uppercase().as_str() {
            "WINTER" => Some(AnimeSeason::Winter),
            "SPRING" => Some(AnimeSeason::Spring),
            "SUMMER" => Some(AnimeSeason::Summer),
            "FALL" | "AUTUMN" => Some(AnimeSeason::Fall),
            _ => None,
        }
    }

    pub fn label_ar(&self) -> &'static str {
        match self {
            AnimeSeason::Winter => "شتاء",
            AnimeSeason::Spring => "ربيع",
            AnimeSeason::Summer => "صيف",
            AnimeSeason::Fall => "خريف",
        }
    }

    fn index(&self) -> i64 {
        match self {
            AnimeSeason::Winter => 0,
            AnimeSeason::Spring => 1,
            AnimeSeason::Summer => 2,
            AnimeSeason::Fall => 3,
        }
    }

    fn from_index(index: i64) -> Self {
        match index.rem_euclid(4) {
            0 => AnimeSeason::Winter,
            1 => AnimeSeason::Spring,
            2 => AnimeSeason::Summer,
            _ => AnimeSeason::Fall,
        }
    }
}

/// AniList season containing a date. AniList counts December as
/// Winter of the *following* year (Winter 2027 starts Dec 2026).
pub fn anime_season_for_date(date: CivilDate) -> (AnimeSeason, i32) {
    match date.month {
        12 => (AnimeSeason::Winter, date.year + 1),
        1 | 2 => (AnimeSeason::Winter, date.year),
        3..=5 => (AnimeSeason::Spring, date.year),
        6..=8 => (AnimeSeason::Summer, date.year),
        _ => (AnimeSeason::Fall, date.year),
    }
}

/// Step `delta` seasons from (season, year), rolling the year.
pub fn shift_anime_season(season: AnimeSeason, year: i32, delta: i32) -> (AnimeSeason, i32) {
    let total = year as i64 * 4 + season.index() + delta as i64;
    (
        AnimeSeason::from_index(total),
        total.div_euclid(4) as i32,
    )
}

/// "شتاء 2027"
pub fn anime_season_label_ar(season: AnimeSeason, year: i32) -> String {
    format!("{} {year}", season.label_ar())
}

pub const ANILIST_SEASONAL_QUERY: &str = "\
query ($season: MediaSeason, $seasonYear: Int, $page: Int, $perPage: Int) {
  Page(page: $page, perPage: $perPage) {
    pageInfo { total currentPage lastPage hasNextPage perPage }
    media(season: $season, seasonYear: $seasonYear, type: ANIME, isAdult: false, sort: POPULARITY_DESC) {
      id
      idMal
      title { romaji english native }
      coverImage { large extraLarge }
      bannerImage
      format
      status
      episodes
      averageScore
      popularity
      genres
      season
      seasonYear
      startDate { year month day }
      nextAiringEpisode { airingAt timeUntilAiring episode }
    }
  }
}";

/// POST body for [`ANILIST_GRAPHQL_URL`]: `{"query": …, "variables": …}`.
/// `page` is clamped to >= 1, `per_page` to AniList's 1..=50.
pub fn anilist_seasonal_request(
    season: AnimeSeason,
    season_year: i32,
    page: u32,
    per_page: u32,
) -> serde_json::Value {
    serde_json::json!({
        "query": ANILIST_SEASONAL_QUERY,
        "variables": {
            "season": season.as_graphql(),
            "seasonYear": season_year,
            "page": page.max(1),
            "perPage": per_page.clamp(1, 50),
        }
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AiringEpisode {
    /// Exact air instant (unix seconds).
    pub airing_at_unix: i64,
    pub episode: u32,
    /// Seconds until airing as reported by AniList (snapshot).
    pub time_until_airing_secs: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnilistTitle {
    pub id: i64,
    pub id_mal: Option<i64>,
    /// Display title: english, else romaji, else native.
    pub title: String,
    pub title_romaji: String,
    pub title_english: String,
    pub title_native: String,
    pub cover: Option<String>,
    pub banner: Option<String>,
    /// TV / MOVIE / OVA / ONA / SPECIAL / MUSIC (raw AniList format).
    pub format: String,
    /// FINISHED / RELEASING / NOT_YET_RELEASED / CANCELLED / HIATUS.
    pub status: String,
    pub episodes: Option<u32>,
    /// 0..=100.
    pub average_score: Option<i64>,
    pub popularity: i64,
    pub genres: Vec<String>,
    pub season: Option<AnimeSeason>,
    pub season_year: Option<i32>,
    /// Full start date when AniList knows all of y/m/d.
    pub start_date: Option<CivilDate>,
    pub next_airing: Option<AiringEpisode>,
}

impl AnilistTitle {
    pub fn is_movie(&self) -> bool {
        self.format.eq_ignore_ascii_case("MOVIE")
    }

    /// Arabic status label for AniList `status` strings.
    pub fn status_label_ar(&self) -> &'static str {
        match self.status.to_ascii_uppercase().as_str() {
            "RELEASING" => "يُعرض الآن",
            "FINISHED" => "انتهى",
            "NOT_YET_RELEASED" => "لم يصدر بعد",
            "CANCELLED" => "أُلغي",
            "HIATUS" => "متوقف مؤقتًا",
            _ => "غير معروف",
        }
    }

    /// Countdown item for the next airing episode (exact instant),
    /// or for a not-yet-released title's start date. None when
    /// AniList gives neither.
    pub fn to_countdown_item(&self, tz_offset_secs: i64) -> Option<CountdownItem> {
        let title_id = format!("anilist:{}", self.id);
        if let Some(next) = &self.next_airing {
            let date = civil_date_at(next.airing_at_unix, tz_offset_secs).to_string_iso();
            let mut item = if self.is_movie() {
                CountdownItem::movie(title_id, self.title.clone(), date)
            } else {
                // AniList does not split seasons; season 1 keeps the
                // episode label/dedupe shape consistent.
                CountdownItem::episode(title_id, self.title.clone(), 1, next.episode, date)
            };
            item.release_unix = Some(next.airing_at_unix);
            item.poster = self.cover.clone();
            item.is_finale = self
                .episodes
                .map(|total| is_season_finale(next.episode, total))
                .unwrap_or(false);
            return Some(item);
        }
        let start = self.start_date?;
        let mut item = if self.is_movie() {
            CountdownItem::movie(title_id, self.title.clone(), start.to_string_iso())
        } else {
            CountdownItem::episode(title_id, self.title.clone(), 1, 1, start.to_string_iso())
        };
        item.poster = self.cover.clone();
        Some(item)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AnilistPageInfo {
    pub total: i64,
    pub current_page: u32,
    pub last_page: u32,
    pub has_next_page: bool,
    pub per_page: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnilistPage {
    pub page_info: AnilistPageInfo,
    pub titles: Vec<AnilistTitle>,
}

fn jstr(v: &serde_json::Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string()
}
fn ji64(v: &serde_json::Value, key: &str) -> Option<i64> {
    v.get(key).and_then(|x| x.as_i64())
}
fn jopt_str(v: &serde_json::Value, key: &str) -> Option<String> {
    let text = jstr(v, key);
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

fn parse_anilist_media(v: &serde_json::Value) -> Option<AnilistTitle> {
    let id = ji64(v, "id").filter(|id| *id > 0)?;
    let title_obj = v.get("title").cloned().unwrap_or_default();
    let title_romaji = jstr(&title_obj, "romaji");
    let title_english = jstr(&title_obj, "english");
    let title_native = jstr(&title_obj, "native");
    let title = [&title_english, &title_romaji, &title_native]
        .into_iter()
        .find(|t| !t.is_empty())?
        .clone();

    let cover_obj = v.get("coverImage").cloned().unwrap_or_default();
    let cover = jopt_str(&cover_obj, "extraLarge").or_else(|| jopt_str(&cover_obj, "large"));

    let start_date = v.get("startDate").and_then(|d| {
        CivilDate::new(
            ji64(d, "year")? as i32,
            ji64(d, "month")? as u32,
            ji64(d, "day")? as u32,
        )
    });

    let next_airing = v.get("nextAiringEpisode").and_then(|n| {
        if n.is_null() {
            return None;
        }
        Some(AiringEpisode {
            airing_at_unix: ji64(n, "airingAt")?,
            episode: ji64(n, "episode").unwrap_or(0).max(0) as u32,
            time_until_airing_secs: ji64(n, "timeUntilAiring").unwrap_or(0),
        })
    });

    Some(AnilistTitle {
        id,
        id_mal: ji64(v, "idMal").filter(|id| *id > 0),
        title,
        title_romaji,
        title_english,
        title_native,
        cover,
        banner: jopt_str(v, "bannerImage"),
        format: jstr(v, "format"),
        status: jstr(v, "status"),
        episodes: ji64(v, "episodes").filter(|n| *n > 0).map(|n| n as u32),
        average_score: ji64(v, "averageScore"),
        popularity: ji64(v, "popularity").unwrap_or(0),
        genres: v
            .get("genres")
            .and_then(|g| g.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|g| g.as_str())
                    .map(|g| g.trim().to_string())
                    .filter(|g| !g.is_empty())
                    .collect()
            })
            .unwrap_or_default(),
        season: AnimeSeason::from_graphql(&jstr(v, "season")),
        season_year: ji64(v, "seasonYear").map(|y| y as i32),
        start_date,
        next_airing,
    })
}

/// Parse an AniList GraphQL response body. Tolerant per-field
/// (missing data stays missing, unusable entries are skipped);
/// a top-level `errors` array or missing `data.Page` is an Err
/// carrying AniList's message(s) for display/logging by the caller.
pub fn parse_anilist_seasonal(v: &serde_json::Value) -> Result<AnilistPage, String> {
    if let Some(errors) = v.get("errors").and_then(|e| e.as_array()) {
        if !errors.is_empty() {
            let messages: Vec<String> = errors
                .iter()
                .map(|e| {
                    let m = jstr(e, "message");
                    if m.is_empty() {
                        "anilist-error".to_string()
                    } else {
                        m
                    }
                })
                .collect();
            return Err(messages.join("; "));
        }
    }
    let page = v
        .get("data")
        .and_then(|d| d.get("Page"))
        .ok_or_else(|| "anilist: missing data.Page".to_string())?;

    let info = page.get("pageInfo").cloned().unwrap_or_default();
    let page_info = AnilistPageInfo {
        total: ji64(&info, "total").unwrap_or(0),
        current_page: ji64(&info, "currentPage").unwrap_or(1).max(0) as u32,
        last_page: ji64(&info, "lastPage").unwrap_or(1).max(0) as u32,
        has_next_page: info
            .get("hasNextPage")
            .and_then(|x| x.as_bool())
            .unwrap_or(false),
        per_page: ji64(&info, "perPage").unwrap_or(0).max(0) as u32,
    };

    let titles = page
        .get("media")
        .and_then(|m| m.as_array())
        .map(|arr| arr.iter().filter_map(parse_anilist_media).collect())
        .unwrap_or_default();

    Ok(AnilistPage { page_info, titles })
}

/// [`parse_anilist_seasonal`] from raw response text.
pub fn parse_anilist_seasonal_str(text: &str) -> Result<AnilistPage, String> {
    let v: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("anilist: bad json: {e}"))?;
    parse_anilist_seasonal(&v)
}

// ---------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const SA: i64 = 3 * 3600; // Saudi tz offset
    // 2026-12-13 00:00 UTC (a Sunday); in Saudi time 03:00 that day.
    const DEC13_UTC: i64 = 1_797_120_000;

    fn date(y: i32, m: u32, d: u32) -> CivilDate {
        CivilDate::new(y, m, d).unwrap()
    }

    #[test]
    fn civil_date_parse_and_validate() {
        assert_eq!(CivilDate::parse("2026-12-13"), Some(date(2026, 12, 13)));
        assert_eq!(
            CivilDate::parse("2026-12-13T20:00:00Z"),
            Some(date(2026, 12, 13))
        );
        assert_eq!(CivilDate::parse(""), None);
        assert_eq!(CivilDate::parse("2026-13-01"), None);
        assert_eq!(CivilDate::parse("2023-02-29"), None); // not a leap year
        assert_eq!(CivilDate::parse("2024-02-29"), Some(date(2024, 2, 29)));
        assert_eq!(CivilDate::parse("13-12-2026"), None);
        assert_eq!(date(2026, 12, 13).to_string_iso(), "2026-12-13");
    }

    #[test]
    fn civil_date_day_math_roundtrip() {
        assert_eq!(date(1970, 1, 1).to_days(), 0);
        assert_eq!(date(2026, 12, 13).to_days() * SECS_PER_DAY, DEC13_UTC);
        for d in [
            date(1970, 1, 1),
            date(2000, 2, 29),
            date(2024, 2, 29),
            date(2026, 12, 31),
            date(2027, 1, 1),
            date(1900, 3, 1),
        ] {
            assert_eq!(CivilDate::from_days(d.to_days()), d);
        }
        assert_eq!(date(2026, 12, 31).add_days(1), date(2027, 1, 1));
        assert_eq!(date(2026, 12, 13).days_until(date(2026, 12, 18)), 5);
        assert_eq!(date(2026, 12, 18).days_until(date(2026, 12, 13)), -5);
    }

    #[test]
    fn weekday_and_arabic_format() {
        assert_eq!(date(1970, 1, 1).weekday_ar(), "الخميس");
        assert_eq!(date(2026, 12, 13).weekday_ar(), "الأحد");
        assert_eq!(date(2026, 12, 18).weekday_ar(), "الجمعة");
        assert_eq!(date(2026, 12, 18).format_ar(), "الجمعة 18 ديسمبر 2026");
        let today = date(2026, 12, 13);
        assert_eq!(relative_day_label(today, today), "اليوم");
        assert_eq!(relative_day_label(date(2026, 12, 14), today), "غدًا");
        assert_eq!(relative_day_label(date(2026, 12, 12), today), "أمس");
        assert_eq!(relative_day_label(date(2026, 12, 16), today), "الأربعاء");
        assert_eq!(
            relative_day_label(date(2027, 1, 20), today),
            "الأربعاء 20 يناير 2027"
        );
    }

    #[test]
    fn unix_local_date_and_start_of_day() {
        // 2026-12-13 00:00 UTC is already 03:00 on the 13th in SA,
        // but still the 12th at UTC-5.
        assert_eq!(civil_date_at(DEC13_UTC, SA), date(2026, 12, 13));
        assert_eq!(civil_date_at(DEC13_UTC, -5 * 3600), date(2026, 12, 12));
        assert_eq!(
            date(2026, 12, 13).start_of_day_unix(SA),
            DEC13_UTC - SA
        );
        assert_eq!(date(2026, 12, 13).start_of_day_unix(0), DEC13_UTC);
    }

    #[test]
    fn arabic_count_plural_rules() {
        assert_eq!(arabic_count(1, UNIT_DAY), "يوم");
        assert_eq!(arabic_count(2, UNIT_DAY), "يومين");
        assert_eq!(arabic_count(3, UNIT_DAY), "3 أيام");
        assert_eq!(arabic_count(10, UNIT_DAY), "10 أيام");
        assert_eq!(arabic_count(11, UNIT_DAY), "11 يومًا");
        assert_eq!(arabic_count(99, UNIT_DAY), "99 يومًا");
        assert_eq!(arabic_count(100, UNIT_DAY), "100 يوم");
        assert_eq!(arabic_count(111, UNIT_DAY), "111 يومًا");
        assert_eq!(arabic_count(1, UNIT_HOUR), "ساعة");
        assert_eq!(arabic_count(2, UNIT_HOUR), "ساعتين");
        assert_eq!(arabic_count(5, UNIT_HOUR), "5 ساعات");
        assert_eq!(arabic_count(40, UNIT_MINUTE), "40 دقيقةً");
    }

    #[test]
    fn countdown_future_days() {
        let now = DEC13_UTC; // Sun 2026-12-13 03:00 SA
        let ep = CountdownItem::episode("tmdb:1", "مسلسل", 2, 5, "2026-12-18");
        let c = countdown(&ep, now, SA).unwrap();
        assert_eq!(c.state, CountdownState::Upcoming);
        assert_eq!(c.calendar_days, 5);
        assert_eq!(c.label_ar, "بعد 5 أيام");
        assert_eq!(c.short_label_ar, "بعد 5 أيام");

        let movie = CountdownItem::movie("tmdb:2", "فيلم", "2026-12-14");
        let c = countdown(&movie, now, SA).unwrap();
        assert_eq!(c.state, CountdownState::Tomorrow);
        assert_eq!(c.calendar_days, 1);
        // Start of tomorrow SA is 21h away: hours are shown.
        assert_eq!(c.label_ar, "غدًا • بعد 21 ساعةً");
        assert_eq!(c.short_label_ar, "غدًا");

        let far = CountdownItem::movie("tmdb:3", "فيلم", "2027-01-24");
        assert_eq!(countdown(&far, now, SA).unwrap().label_ar, "بعد 42 يومًا");
    }

    #[test]
    fn countdown_today_hours_and_minutes() {
        let now = DEC13_UTC;
        let in_5h = CountdownItem::episode("tmdb:1", "مسلسل", 1, 1, "2026-12-13")
            .with_release_unix(Some(now + 5 * 3600));
        let c = countdown(&in_5h, now, SA).unwrap();
        assert_eq!(c.state, CountdownState::Today);
        assert_eq!(c.label_ar, "اليوم • بعد 5 ساعات");
        assert_eq!((c.days, c.hours, c.minutes), (0, 5, 0));

        let in_40m = CountdownItem::episode("tmdb:1", "مسلسل", 1, 1, "2026-12-13")
            .with_release_unix(Some(now + 40 * 60));
        assert_eq!(
            countdown(&in_40m, now, SA).unwrap().label_ar,
            "اليوم • بعد 40 دقيقةً"
        );

        let in_30s = CountdownItem::episode("tmdb:1", "مسلسل", 1, 1, "2026-12-13")
            .with_release_unix(Some(now + 30));
        assert_eq!(
            countdown(&in_30s, now, SA).unwrap().label_ar,
            "اليوم • بعد أقل من دقيقة"
        );
    }

    #[test]
    fn countdown_released_labels() {
        let now = DEC13_UTC;
        let today = CountdownItem::episode("tmdb:1", "مسلسل", 1, 1, "2026-12-13");
        // Date-only item: released at local start-of-day (03:00 SA
        // is past midnight), so it reads as out today.
        let c = countdown(&today, now, SA).unwrap();
        assert_eq!(c.state, CountdownState::Released);
        assert_eq!(c.label_ar, "صدرت الحلقة اليوم");
        assert_eq!(c.short_label_ar, "صدر");

        let yesterday = CountdownItem::movie("tmdb:2", "فيلم", "2026-12-12");
        assert_eq!(
            countdown(&yesterday, now, SA).unwrap().label_ar,
            "صدر الفيلم أمس"
        );

        let last_week = CountdownItem::episode("tmdb:1", "مسلسل", 1, 1, "2026-12-06");
        let c = countdown(&last_week, now, SA).unwrap();
        assert_eq!(c.calendar_days, -7);
        assert_eq!(c.label_ar, "صدرت الحلقة قبل 7 أيام");
        assert_eq!((c.days, c.hours, c.minutes), (0, 0, 0));

        let dateless = CountdownItem::movie("tmdb:9", "فيلم", "");
        assert!(countdown(&dateless, now, SA).is_none());
    }

    #[test]
    fn episode_label_and_dedupe_id() {
        let ep = CountdownItem::episode("tmdb:1399", "مسلسل", 2, 5, "2026-12-18");
        assert_eq!(ep.episode_label_ar(), "الموسم 2 • الحلقة 5");
        assert_eq!(ep.dedupe_id(), "ep:tmdb:1399:s2e5");
        let finale = ep.clone().with_finale(true);
        assert_eq!(
            finale.episode_label_ar(),
            "الموسم 2 • الحلقة 5 • الحلقة الختامية"
        );
        // Date change does not change the dedupe identity.
        let moved = CountdownItem::episode("tmdb:1399", "مسلسل", 2, 5, "2026-12-25");
        assert_eq!(moved.dedupe_id(), ep.dedupe_id());

        let movie = CountdownItem::movie("tmdb:42", "فيلم", "2027-01-01");
        assert_eq!(movie.episode_label_ar(), "");
        assert_eq!(movie.dedupe_id(), "movie:tmdb:42");
    }

    #[test]
    fn calendar_grouping() {
        let now = DEC13_UTC;
        let items = vec![
            CountdownItem::episode("tmdb:1", "أ", 1, 2, "2026-12-14"),
            CountdownItem::episode("tmdb:1", "أ", 1, 1, "2026-12-13")
                .with_release_unix(Some(now + 3600)),
            CountdownItem::movie("tmdb:2", "ب", "2026-12-14"),
            CountdownItem::episode("tmdb:3", "ج", 1, 1, "2026-12-12"), // released
            CountdownItem::movie("tmdb:4", "د", ""),                    // dateless
            CountdownItem::movie("tmdb:5", "هـ", "2027-02-01"),
        ];
        let groups = group_by_day(&items, now, SA, false);
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].date, date(2026, 12, 13));
        assert!(groups[0].is_today);
        assert_eq!(groups[0].label_ar, "اليوم • الأحد 13 ديسمبر");
        assert_eq!(groups[1].date, date(2026, 12, 14));
        assert_eq!(groups[1].label_ar, "غدًا • الاثنين 14 ديسمبر");
        assert_eq!(groups[1].items.len(), 2);
        assert_eq!(groups[2].label_ar, "الاثنين 1 فبراير 2027");

        let with_past = group_by_day(&items, now, SA, true);
        assert_eq!(with_past.len(), 4);
        assert_eq!(with_past[0].date, date(2026, 12, 12));
        assert_eq!(with_past[0].label_ar, "أمس • السبت 12 ديسمبر");
        assert_eq!(with_past[0].calendar_days, -1);
    }

    #[test]
    fn series_status_labels() {
        assert_eq!(series_status_label_ar("Returning Series", false), "مسلسل مستمر");
        assert_eq!(series_status_label_ar("Ended", false), "انتهى");
        assert_eq!(series_status_label_ar("Canceled", false), "أُلغي");
        assert_eq!(series_status_label_ar("cancelled", false), "أُلغي");
        assert_eq!(series_status_label_ar("In Production", false), "قيد الإنتاج");
        assert_eq!(series_status_label_ar("Released", false), "صدر");
        assert_eq!(series_status_label_ar("", false), "غير معروف");
        assert_eq!(series_status_label_ar("Something Else", false), "Something Else");
        // Finale promotes a running series, never an ended one.
        assert_eq!(
            series_status_label_ar("Returning Series", true),
            "الحلقة الختامية قادمة"
        );
        assert_eq!(series_status_label_ar("Ended", true), "انتهى");

        assert!(SeriesStatus::from_tmdb("Returning Series").is_active());
        assert!(SeriesStatus::from_tmdb("Ended").is_finished());
        assert!(episode_type_is_finale("finale"));
        assert!(!episode_type_is_finale("mid_season"));
        assert!(is_season_finale(10, 10));
        assert!(!is_season_finale(9, 10));
        assert!(!is_season_finale(1, 0));
    }

    fn notify_fixture() -> Vec<CountdownItem> {
        vec![
            // Followed series episode, released today (start-of-day).
            CountdownItem::episode("tmdb:1", "مسلسلي", 2, 5, "2026-12-13")
                .with_followed(true),
            // Same episode duplicated from another source row.
            CountdownItem::episode("tmdb:1", "مسلسلي", 2, 5, "2026-12-13")
                .with_followed(true),
            // Not followed, but a followed actor (person 77) is in it.
            CountdownItem::movie("tmdb:2", "فيلم الممثل", "2026-12-12")
                .with_person_ids(vec![10, 77]),
            // Not followed at all.
            CountdownItem::movie("tmdb:3", "فيلم غريب", "2026-12-13"),
            // Followed but still in the future.
            CountdownItem::episode("tmdb:4", "قادم", 1, 1, "2026-12-20")
                .with_followed(true),
            // Followed but released long ago (outside grace).
            CountdownItem::episode("tmdb:5", "قديم", 1, 1, "2026-11-01")
                .with_followed(true),
        ]
    }

    #[test]
    fn due_notifications_rules() {
        let now = DEC13_UTC;
        let mut prefs = NotifyPrefs::default();
        prefs.followed_person_ids.insert(77);
        let due = due_notifications(&notify_fixture(), &prefs, &HashSet::new(), now, SA);
        assert_eq!(due.len(), 2);
        // Sorted by release: the Dec-12 movie first.
        assert_eq!(due[0].dedupe_id, "movie:tmdb:2");
        assert_eq!(due[0].reason, NotifyReason::FollowedActor);
        assert_eq!(due[0].matched_person_ids, vec![77]);
        assert!(due[0].body_ar.contains("بمشاركة ممثل تتابعه"));
        assert_eq!(due[1].dedupe_id, "ep:tmdb:1:s2e5");
        assert_eq!(due[1].reason, NotifyReason::FollowedTitle);
        assert_eq!(
            due[1].body_ar,
            "صدرت حلقة جديدة من «مسلسلي» — الموسم 2 • الحلقة 5"
        );

        // Already-notified ids suppress re-notification.
        let already: HashSet<String> = ["ep:tmdb:1:s2e5".to_string()].into_iter().collect();
        let due = due_notifications(&notify_fixture(), &prefs, &already, now, SA);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].dedupe_id, "movie:tmdb:2");

        // Master switch and per-kind switches.
        let off = NotifyPrefs {
            enabled: false,
            ..prefs.clone()
        };
        assert!(due_notifications(&notify_fixture(), &off, &HashSet::new(), now, SA).is_empty());
        let no_movies = NotifyPrefs {
            notify_movies: false,
            ..prefs.clone()
        };
        let due = due_notifications(&notify_fixture(), &no_movies, &HashSet::new(), now, SA);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].kind, ItemKind::Episode);
    }

    #[test]
    fn due_notifications_lead_time_and_wakeup() {
        let now = DEC13_UTC;
        let items = vec![
            CountdownItem::episode("tmdb:4", "قادم", 1, 1, "2026-12-14").with_followed(true)
        ];
        // Release = start of Dec 14 SA = 21h from now.
        let prefs = NotifyPrefs {
            lead_secs: 24 * 3600,
            ..NotifyPrefs::default()
        };
        let due = due_notifications(&items, &prefs, &HashSet::new(), now, SA);
        assert_eq!(due.len(), 1);
        assert!(due[0].body_ar.starts_with("حلقة جديدة من «قادم»"));

        let no_lead = NotifyPrefs::default();
        assert!(due_notifications(&items, &no_lead, &HashSet::new(), now, SA).is_empty());
        assert_eq!(
            next_wakeup_unix(&items, &no_lead, &HashSet::new(), now, SA),
            Some(date(2026, 12, 14).start_of_day_unix(SA))
        );
        let already: HashSet<String> = ["ep:tmdb:4:s1e1".to_string()].into_iter().collect();
        assert_eq!(
            next_wakeup_unix(&items, &no_lead, &already, now, SA),
            None
        );
    }

    #[test]
    fn prune_notified_drops_stale() {
        let now = DEC13_UTC;
        let notified: HashMap<String, i64> = [
            ("fresh".to_string(), now - 3600),
            ("stale".to_string(), now - 40 * SECS_PER_DAY),
        ]
        .into_iter()
        .collect();
        let kept = prune_notified(&notified, now, 30 * SECS_PER_DAY);
        assert_eq!(kept.len(), 1);
        assert!(kept.contains_key("fresh"));
    }

    #[test]
    fn anime_season_math() {
        assert_eq!(
            anime_season_for_date(date(2026, 12, 13)),
            (AnimeSeason::Winter, 2027)
        );
        assert_eq!(
            anime_season_for_date(date(2027, 1, 15)),
            (AnimeSeason::Winter, 2027)
        );
        assert_eq!(
            anime_season_for_date(date(2026, 4, 1)),
            (AnimeSeason::Spring, 2026)
        );
        assert_eq!(
            anime_season_for_date(date(2026, 7, 1)),
            (AnimeSeason::Summer, 2026)
        );
        assert_eq!(
            anime_season_for_date(date(2026, 10, 1)),
            (AnimeSeason::Fall, 2026)
        );
        assert_eq!(
            shift_anime_season(AnimeSeason::Fall, 2026, 1),
            (AnimeSeason::Winter, 2027)
        );
        assert_eq!(
            shift_anime_season(AnimeSeason::Winter, 2027, -1),
            (AnimeSeason::Fall, 2026)
        );
        assert_eq!(
            shift_anime_season(AnimeSeason::Spring, 2026, 6),
            (AnimeSeason::Fall, 2027)
        );
        assert_eq!(anime_season_label_ar(AnimeSeason::Winter, 2027), "شتاء 2027");
        assert_eq!(AnimeSeason::from_graphql("FALL"), Some(AnimeSeason::Fall));
        assert_eq!(AnimeSeason::from_graphql(""), None);
    }

    #[test]
    fn anilist_request_builder() {
        let body = anilist_seasonal_request(AnimeSeason::Winter, 2027, 0, 500);
        assert!(body["query"].as_str().unwrap().contains("nextAiringEpisode"));
        assert_eq!(body["variables"]["season"], "WINTER");
        assert_eq!(body["variables"]["seasonYear"], 2027);
        assert_eq!(body["variables"]["page"], 1); // clamped
        assert_eq!(body["variables"]["perPage"], 50); // clamped
    }

    #[test]
    fn anilist_response_parser() {
        let airing_at = DEC13_UTC + 2 * SECS_PER_DAY;
        let text = format!(
            r#"{{
              "data": {{"Page": {{
                "pageInfo": {{"total": 120, "currentPage": 1, "lastPage": 3,
                              "hasNextPage": true, "perPage": 50}},
                "media": [
                  {{"id": 101, "idMal": 202,
                    "title": {{"romaji": "Romaji Name", "english": "English Name",
                               "native": "Native"}},
                    "coverImage": {{"large": "https://img/large.jpg",
                                    "extraLarge": "https://img/xl.jpg"}},
                    "bannerImage": "https://img/banner.jpg",
                    "format": "TV", "status": "RELEASING", "episodes": 12,
                    "averageScore": 85, "popularity": 50000,
                    "genres": ["Action", "Drama"],
                    "season": "WINTER", "seasonYear": 2027,
                    "startDate": {{"year": 2026, "month": 12, "day": 5}},
                    "nextAiringEpisode": {{"airingAt": {airing_at},
                                           "timeUntilAiring": 172800,
                                           "episode": 12}}}},
                  {{"id": 102,
                    "title": {{"romaji": "Movie Romaji", "english": null,
                               "native": null}},
                    "format": "MOVIE", "status": "NOT_YET_RELEASED",
                    "season": "WINTER", "seasonYear": 2027,
                    "startDate": {{"year": 2027, "month": 1, "day": 20}},
                    "nextAiringEpisode": null}},
                  {{"id": 103, "title": {{"romaji": null, "english": null,
                                           "native": null}}}},
                  null
                ]
              }}}}
            }}"#
        );
        let page = parse_anilist_seasonal_str(&text).unwrap();
        assert_eq!(page.page_info.total, 120);
        assert!(page.page_info.has_next_page);
        assert_eq!(page.titles.len(), 2); // titleless + null skipped

        let show = &page.titles[0];
        assert_eq!(show.title, "English Name");
        assert_eq!(show.cover.as_deref(), Some("https://img/xl.jpg"));
        assert_eq!(show.season, Some(AnimeSeason::Winter));
        assert_eq!(show.start_date, Some(date(2026, 12, 5)));
        assert_eq!(show.status_label_ar(), "يُعرض الآن");
        let next = show.next_airing.as_ref().unwrap();
        assert_eq!(next.episode, 12);
        assert_eq!(next.airing_at_unix, airing_at);

        // Episode 12 of 12 -> finale countdown item with exact instant.
        let item = show.to_countdown_item(SA).unwrap();
        assert_eq!(item.kind, ItemKind::Episode);
        assert_eq!(item.dedupe_id(), "ep:anilist:101:s1e12");
        assert!(item.is_finale);
        assert_eq!(item.release_unix, Some(airing_at));
        let c = countdown(&item, DEC13_UTC, SA).unwrap();
        assert_eq!(c.calendar_days, 2);
        assert_eq!(c.label_ar, "بعد يومين");

        let movie = &page.titles[1];
        assert_eq!(movie.title, "Movie Romaji");
        assert!(movie.is_movie());
        let item = movie.to_countdown_item(SA).unwrap();
        assert_eq!(item.kind, ItemKind::Movie);
        assert_eq!(item.date, "2027-01-20");
    }

    #[test]
    fn anilist_errors_and_garbage() {
        let err = parse_anilist_seasonal_str(
            r#"{"errors":[{"message":"Invalid season"}],"data":null}"#,
        )
        .unwrap_err();
        assert_eq!(err, "Invalid season");
        assert!(parse_anilist_seasonal_str("{}").is_err());
        assert!(parse_anilist_seasonal_str("not json").is_err());
        // Empty page is fine.
        let page =
            parse_anilist_seasonal_str(r#"{"data":{"Page":{"media":[]}}}"#).unwrap();
        assert!(page.titles.is_empty());
    }

    #[test]
    fn sort_upcoming_orders_and_sinks_dateless() {
        let mut items = vec![
            CountdownItem::movie("tmdb:3", "ج", ""),
            CountdownItem::movie("tmdb:2", "ب", "2026-12-20"),
            CountdownItem::movie("tmdb:1", "أ", "2026-12-14"),
        ];
        sort_upcoming(&mut items, SA);
        let ids: Vec<&str> = items.iter().map(|i| i.title_id.as_str()).collect();
        assert_eq!(ids, ["tmdb:1", "tmdb:2", "tmdb:3"]);
    }
}
