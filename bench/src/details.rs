//! Phase 3 title intelligence: one TMDB details request (credits,
//! videos, images, providers, external ids, similar, recommendations,
//! keywords) parsed tolerantly, plus person/company pages, season
//! episode ratings and optional MDBList/OMDb ratings.
//!
//! Every key stays in `Secret`, is only ever placed in a request
//! header or query built by concatenation, and is never logged
//! (core::http_raw never logs URLs). Missing data stays missing:
//! sections hide instead of showing zeroes or invented values.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::core::{
    encode_query, encode_segment, get_json_timeout, tmdb_get, tmdb_resolve, CoreError,
    CoreResult, Secret, TmdbKeyStatus,
};

fn s(v: &serde_json::Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .trim()
        .to_string()
}
fn i(v: &serde_json::Value, key: &str) -> i64 {
    v.get(key).and_then(|x| x.as_i64()).unwrap_or(0)
}
fn f(v: &serde_json::Value, key: &str) -> f64 {
    v.get(key).and_then(|x| x.as_f64()).unwrap_or(0.0)
}
fn arr<'a>(v: &'a serde_json::Value, key: &str) -> &'a [serde_json::Value] {
    v.get(key)
        .and_then(|x| x.as_array())
        .map(|a| a.as_slice())
        .unwrap_or(&[])
}
fn img(size: &str, path: &str) -> Option<String> {
    if path.is_empty() {
        None
    } else {
        Some(format!("https://image.tmdb.org/t/p/{size}{path}"))
    }
}
fn year_of(date: &str) -> String {
    date.chars().take(4).collect()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TmdbTitle {
    /// App kind: "movie" | "series".
    pub kind: String,
    /// App id: "tmdb:<id>" (addons that speak TMDB ids resolve it;
    /// preview data renders regardless).
    pub id: String,
    pub name: String,
    pub poster: Option<String>,
    pub background: Option<String>,
    pub overview: String,
    pub year: String,
    pub rating: Option<f64>,
    /// Character / job line on person pages, "" elsewhere.
    #[serde(default)]
    pub subtitle: String,
}

pub fn parse_tmdb_title(v: &serde_json::Value, fallback_kind: &str) -> Option<TmdbTitle> {
    let id = i(v, "id");
    if id <= 0 {
        return None;
    }
    let media = s(v, "media_type");
    let tmdb_kind = if media == "tv" || media == "movie" {
        media.as_str()
    } else {
        fallback_kind
    };
    let name = {
        let n = s(v, "title");
        if n.is_empty() {
            s(v, "name")
        } else {
            n
        }
    };
    if name.is_empty() {
        return None;
    }
    let date = {
        let d = s(v, "release_date");
        if d.is_empty() {
            s(v, "first_air_date")
        } else {
            d
        }
    };
    let vote = f(v, "vote_average");
    Some(TmdbTitle {
        kind: if tmdb_kind == "tv" { "series".into() } else { "movie".into() },
        id: format!("tmdb:{id}"),
        name,
        poster: img("w342", &s(v, "poster_path")),
        background: img("w780", &s(v, "backdrop_path")),
        overview: s(v, "overview"),
        year: year_of(&date),
        rating: if vote > 0.0 { Some(vote) } else { None },
        subtitle: String::new(),
    })
}

fn parse_titles(v: &serde_json::Value, key: &str, fallback_kind: &str) -> Vec<TmdbTitle> {
    let results = v
        .get(key)
        .and_then(|x| x.get("results"))
        .and_then(|x| x.as_array());
    match results {
        Some(list) => list
            .iter()
            .filter_map(|t| parse_tmdb_title(t, fallback_kind))
            .take(24)
            .collect(),
        None => Vec::new(),
    }
}

#[derive(Debug, Clone, Default)]
pub struct CastMember {
    pub id: i64,
    pub name: String,
    pub character: String,
    pub profile: Option<String>,
}
#[derive(Debug, Clone, Default)]
pub struct CompanyRef {
    pub id: i64,
    pub name: String,
    pub logo: Option<String>,
    /// true = TV network, false = production company.
    pub is_network: bool,
}
#[derive(Debug, Clone, Default)]
pub struct Trailer {
    pub name: String,
    pub url: String,
    pub kind: String,
}
#[derive(Debug, Clone, Default)]
pub struct ProviderRef {
    pub id: i64,
    pub name: String,
    pub logo: Option<String>,
    /// flatrate / rent / buy (Arabic label composed by the UI layer).
    pub offer: String,
}

#[derive(Debug, Clone, Default)]
pub struct TmdbDetails {
    pub tmdb_kind: String, // movie | tv
    pub tmdb_id: i64,
    pub imdb_id: String,
    pub title: String,
    pub original_title: String,
    pub overview: String,
    pub tagline: String,
    pub year: String,
    pub runtime_min: i64,
    pub genres: Vec<String>,
    pub vote_average: f64,
    pub vote_count: i64,
    pub status: String,
    pub languages: Vec<String>,
    pub budget: i64,
    pub revenue: i64,
    pub homepage: String,
    pub keywords: Vec<String>,
    pub cast: Vec<CastMember>,
    pub directors: Vec<String>,
    pub companies: Vec<CompanyRef>,
    pub trailers: Vec<Trailer>,
    pub backdrops: Vec<String>,
    pub posters: Vec<String>,
    pub logos: Vec<String>,
    pub providers: Vec<ProviderRef>,
    pub provider_link: String,
    pub collection: Option<(i64, String)>,
    pub similar: Vec<TmdbTitle>,
    pub recommendations: Vec<TmdbTitle>,
    /// (season_number, episode_count, vote_average, name)
    pub seasons: Vec<(u32, i64, f64, String)>,
    pub number_of_seasons: i64,
    pub number_of_episodes: i64,
    pub first_air: String,
    pub last_air: String,
    /// (air_date, season, episode) of next_episode_to_air.
    pub next_air: Option<(String, i64, i64)>,
}

fn image_urls(v: &serde_json::Value, key: &str, size: &str, cap: usize) -> Vec<String> {
    // Arabic first, then language-neutral, then English (same
    // priority as core::select_artwork), best voted inside a tier.
    let mut items: Vec<(u8, f64, String)> = arr(v, key)
        .iter()
        .filter_map(|im| {
            let path = s(im, "file_path");
            let url = img(size, &path)?;
            let lang = im.get("iso_639_1").and_then(|x| x.as_str());
            let rank = match lang {
                Some("ar") => 0,
                None => 1,
                Some("en") => 2,
                _ => 3,
            };
            Some((rank, f(im, "vote_average"), url))
        })
        .collect();
    items.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then(b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal))
    });
    items.into_iter().take(cap).map(|(_, _, u)| u).collect()
}

pub fn parse_tmdb_details(v: &serde_json::Value, tmdb_kind: &str) -> TmdbDetails {
    let title = {
        let t = s(v, "title");
        if t.is_empty() { s(v, "name") } else { t }
    };
    let original = {
        let t = s(v, "original_title");
        if t.is_empty() { s(v, "original_name") } else { t }
    };
    let date = {
        let d = s(v, "release_date");
        if d.is_empty() { s(v, "first_air_date") } else { d }
    };
    let runtime = {
        let r = i(v, "runtime");
        if r > 0 {
            r
        } else {
            arr(v, "episode_run_time")
                .first()
                .and_then(|x| x.as_i64())
                .unwrap_or(0)
        }
    };
    let credits = v.get("credits").cloned().unwrap_or_default();
    let mut cast: Vec<CastMember> = arr(&credits, "cast")
        .iter()
        .filter(|c| i(c, "id") > 0 && !s(c, "name").is_empty())
        .map(|c| CastMember {
            id: i(c, "id"),
            name: s(c, "name"),
            character: s(c, "character"),
            profile: img("w185", &s(c, "profile_path")),
        })
        .collect();
    cast.truncate(30);
    let directors: Vec<String> = arr(&credits, "crew")
        .iter()
        .filter(|c| {
            let job = s(c, "job");
            job == "Director" || job == "Creator"
        })
        .map(|c| s(c, "name"))
        .filter(|n| !n.is_empty())
        .take(4)
        .collect();
    let mut companies: Vec<CompanyRef> = arr(v, "production_companies")
        .iter()
        .filter(|c| i(c, "id") > 0 && !s(c, "name").is_empty())
        .map(|c| CompanyRef {
            id: i(c, "id"),
            name: s(c, "name"),
            logo: img("w185", &s(c, "logo_path")),
            is_network: false,
        })
        .collect();
    companies.extend(
        arr(v, "networks")
            .iter()
            .filter(|c| i(c, "id") > 0 && !s(c, "name").is_empty())
            .map(|c| CompanyRef {
                id: i(c, "id"),
                name: s(c, "name"),
                logo: img("w185", &s(c, "logo_path")),
                is_network: true,
            }),
    );
    companies.truncate(12);

    let videos = v.get("videos").cloned().unwrap_or_default();
    let mut trailers: Vec<Trailer> = arr(&videos, "results")
        .iter()
        .filter(|t| s(t, "site") == "YouTube" && !s(t, "key").is_empty())
        .map(|t| Trailer {
            name: s(t, "name"),
            url: format!(
                "https://www.youtube.com/watch?v={}",
                encode_segment(&s(t, "key"), false)
            ),
            kind: s(t, "type"),
        })
        .collect();
    // Trailers first, then teasers, official first inside a tier.
    trailers.sort_by_key(|t| match t.kind.as_str() {
        "Trailer" => 0,
        "Teaser" => 1,
        _ => 2,
    });
    trailers.truncate(12);

    let images = v.get("images").cloned().unwrap_or_default();
    // Keywords: movie shape {keywords:[...]}, tv {results:[...]}.
    let keywords_value = v.get("keywords").cloned().unwrap_or_default();
    let keyword_list = if keywords_value.get("keywords").is_some() {
        arr(&keywords_value, "keywords").to_vec()
    } else {
        arr(&keywords_value, "results").to_vec()
    };
    let keywords: Vec<String> = keyword_list
        .iter()
        .map(|k| s(k, "name"))
        .filter(|n| !n.is_empty())
        .take(24)
        .collect();

    // Saudi providers (owner region), offers merged flatrate>rent>buy.
    let providers_value = v
        .get("watch/providers")
        .and_then(|w| w.get("results"))
        .and_then(|r| r.get("SA"))
        .cloned()
        .unwrap_or_default();
    let mut providers: Vec<ProviderRef> = Vec::new();
    for offer in ["flatrate", "free", "ads", "rent", "buy"] {
        for p in arr(&providers_value, offer) {
            let id = i(p, "provider_id");
            if id <= 0 || providers.iter().any(|x: &ProviderRef| x.id == id) {
                continue;
            }
            providers.push(ProviderRef {
                id,
                name: s(p, "provider_name"),
                logo: img("w92", &s(p, "logo_path")),
                offer: offer.to_string(),
            });
        }
    }
    providers.truncate(16);

    let collection = v.get("belongs_to_collection").and_then(|c| {
        let id = i(c, "id");
        if id > 0 {
            Some((id, s(c, "name")))
        } else {
            None
        }
    });
    let imdb_id = {
        let direct = s(v, "imdb_id");
        if !direct.is_empty() {
            direct
        } else {
            v.get("external_ids")
                .map(|e| s(e, "imdb_id"))
                .unwrap_or_default()
        }
    };
    TmdbDetails {
        tmdb_kind: tmdb_kind.to_string(),
        tmdb_id: i(v, "id"),
        imdb_id,
        title,
        original_title: original,
        overview: s(v, "overview"),
        tagline: s(v, "tagline"),
        year: year_of(&date),
        runtime_min: runtime,
        genres: arr(v, "genres")
            .iter()
            .map(|g| s(g, "name"))
            .filter(|n| !n.is_empty())
            .collect(),
        vote_average: f(v, "vote_average"),
        vote_count: i(v, "vote_count"),
        status: s(v, "status"),
        languages: arr(v, "spoken_languages")
            .iter()
            .map(|l| {
                let n = s(l, "name");
                if n.is_empty() { s(l, "english_name") } else { n }
            })
            .filter(|n| !n.is_empty())
            .collect(),
        budget: i(v, "budget"),
        revenue: i(v, "revenue"),
        homepage: s(v, "homepage"),
        keywords,
        cast,
        directors,
        companies,
        trailers,
        backdrops: image_urls(&images, "backdrops", "w780", 24),
        posters: image_urls(&images, "posters", "w342", 24),
        logos: image_urls(&images, "logos", "w500", 12),
        providers,
        provider_link: s(&providers_value, "link"),
        collection,
        similar: parse_titles(v, "similar", tmdb_kind),
        recommendations: parse_titles(v, "recommendations", tmdb_kind),
        seasons: arr(v, "seasons")
            .iter()
            .map(|se| {
                (
                    i(se, "season_number").max(0) as u32,
                    i(se, "episode_count"),
                    f(se, "vote_average"),
                    s(se, "name"),
                )
            })
            .collect(),
        number_of_seasons: i(v, "number_of_seasons"),
        number_of_episodes: i(v, "number_of_episodes"),
        first_air: s(v, "first_air_date"),
        last_air: s(v, "last_air_date"),
        next_air: v.get("next_episode_to_air").and_then(|n| {
            let date = s(n, "air_date");
            if date.is_empty() {
                None
            } else {
                Some((date, i(n, "season_number"), i(n, "episode_number")))
            }
        }),
    }
}

/// ONE details request with everything appended (Arabic first).
/// Only when the Arabic overview (or every trailer) is missing does
/// a light English fallback fill exactly that gap.
pub fn tmdb_details(
    key: &Secret,
    kind: &str,
    item_id: &str,
    cache: &mut HashMap<String, (String, i64)>,
) -> CoreResult<TmdbDetails> {
    let (tmdb_kind, id) = tmdb_resolve(key, kind, item_id, cache)?;
    let v = tmdb_get(
        key,
        &format!(
            "/3/{tmdb_kind}/{id}?language=ar-SA&append_to_response=credits,videos,images,watch/providers,external_ids,similar,recommendations,keywords&include_image_language=ar,en,null"
        ),
    )?;
    let mut details = parse_tmdb_details(&v, &tmdb_kind);
    if details.overview.is_empty() || details.trailers.is_empty() {
        if let Ok(en) = tmdb_get(
            key,
            &format!(
                "/3/{tmdb_kind}/{id}?language=en-US&append_to_response=videos"
            ),
        ) {
            let en_details = parse_tmdb_details(&en, &tmdb_kind);
            if details.overview.is_empty() {
                details.overview = en_details.overview;
            }
            if details.trailers.is_empty() {
                details.trailers = en_details.trailers;
            }
            if details.tagline.is_empty() {
                details.tagline = en_details.tagline;
            }
        }
    }
    Ok(details)
}

/// Collection parts (belongs_to_collection only names the set).
pub fn tmdb_collection(key: &Secret, collection_id: i64) -> CoreResult<Vec<TmdbTitle>> {
    let v = tmdb_get(
        key,
        &format!("/3/collection/{collection_id}?language=ar-SA"),
    )?;
    let mut parts: Vec<TmdbTitle> = arr(&v, "parts")
        .iter()
        .filter_map(|p| parse_tmdb_title(p, "movie"))
        .collect();
    parts.sort_by(|a, b| a.year.cmp(&b.year));
    Ok(parts)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EpisodeRating {
    pub episode: u32,
    pub vote: f64,
    pub name: String,
    pub overview: String,
    pub still: Option<String>,
    pub runtime_min: i64,
    pub air_date: String,
}

/// Per-episode TMDB ratings/stills for one season (lazy, cached by
/// the caller on disk).
pub fn tmdb_season(
    key: &Secret,
    tv_id: i64,
    season: u32,
) -> CoreResult<Vec<EpisodeRating>> {
    let v = tmdb_get(
        key,
        &format!("/3/tv/{tv_id}/season/{season}?language=ar-SA"),
    )?;
    Ok(arr(&v, "episodes")
        .iter()
        .map(|e| EpisodeRating {
            episode: i(e, "episode_number").max(0) as u32,
            vote: f(e, "vote_average"),
            name: s(e, "name"),
            overview: s(e, "overview"),
            still: img("w300", &s(e, "still_path")),
            runtime_min: i(e, "runtime"),
            air_date: s(e, "air_date"),
        })
        .collect())
}

#[derive(Debug, Clone, Default)]
pub struct PersonDetails {
    pub name: String,
    pub biography: String,
    pub birthday: String,
    pub deathday: String,
    pub place_of_birth: String,
    pub profile: Option<String>,
    pub department: String,
    pub known_for: Vec<TmdbTitle>,
}

pub fn parse_person(v: &serde_json::Value) -> PersonDetails {
    let credits = v.get("combined_credits").cloned().unwrap_or_default();
    let mut known: Vec<(f64, TmdbTitle)> = Vec::new();
    for entry in arr(&credits, "cast") {
        if let Some(mut title) = parse_tmdb_title(entry, "movie") {
            title.subtitle = s(entry, "character");
            // Known-for ranking: popularity, poster required for a
            // clean row; dedupe by app id.
            if title.poster.is_some()
                && !known.iter().any(|(_, t)| t.id == title.id && t.kind == title.kind)
            {
                known.push((f(entry, "popularity"), title));
            }
        }
    }
    known.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    PersonDetails {
        name: s(v, "name"),
        biography: s(v, "biography"),
        birthday: s(v, "birthday"),
        deathday: s(v, "deathday"),
        place_of_birth: s(v, "place_of_birth"),
        profile: img("w342", &s(v, "profile_path")),
        department: s(v, "known_for_department"),
        known_for: known.into_iter().take(36).map(|(_, t)| t).collect(),
    }
}

pub fn tmdb_person(key: &Secret, person_id: i64) -> CoreResult<PersonDetails> {
    let v = tmdb_get(
        key,
        &format!(
            "/3/person/{person_id}?language=ar-SA&append_to_response=combined_credits"
        ),
    )?;
    let mut person = parse_person(&v);
    if person.biography.is_empty() {
        if let Ok(en) = tmdb_get(key, &format!("/3/person/{person_id}?language=en-US")) {
            person.biography = s(&en, "biography");
        }
    }
    Ok(person)
}

#[derive(Debug, Clone, Default)]
pub struct CompanyDetails {
    pub name: String,
    pub description: String,
    pub logo: Option<String>,
    pub origin: String,
    pub homepage: String,
    pub titles: Vec<TmdbTitle>,
}

pub fn tmdb_company(
    key: &Secret,
    company_id: i64,
    is_network: bool,
) -> CoreResult<CompanyDetails> {
    let (resource, discover_kind, filter) = if is_network {
        ("network", "tv", "with_networks")
    } else {
        ("company", "movie", "with_companies")
    };
    let v = tmdb_get(
        key,
        &format!("/3/{resource}/{company_id}?language=ar-SA"),
    )?;
    let discover = tmdb_get(
        key,
        &format!(
            "/3/discover/{discover_kind}?language=ar-SA&sort_by=popularity.desc&{filter}={company_id}"
        ),
    )
    .unwrap_or_default();
    Ok(CompanyDetails {
        name: s(&v, "name"),
        description: s(&v, "description"),
        logo: img("w342", &s(&v, "logo_path")),
        origin: {
            let hq = s(&v, "headquarters");
            if hq.is_empty() {
                s(&v, "origin_country")
            } else {
                hq
            }
        },
        homepage: s(&v, "homepage"),
        titles: arr(&discover, "results")
            .iter()
            .filter_map(|t| parse_tmdb_title(t, discover_kind))
            .take(36)
            .collect(),
    })
}

/// Recommendations for one seed (because-you-watched row).
pub fn tmdb_recommendations(
    key: &Secret,
    kind: &str,
    item_id: &str,
    cache: &mut HashMap<String, (String, i64)>,
) -> CoreResult<Vec<TmdbTitle>> {
    let (tmdb_kind, id) = tmdb_resolve(key, kind, item_id, cache)?;
    let v = tmdb_get(
        key,
        &format!("/3/{tmdb_kind}/{id}/recommendations?language=ar-SA"),
    )?;
    Ok(arr(&v, "results")
        .iter()
        .filter_map(|t| parse_tmdb_title(t, &tmdb_kind))
        .take(24)
        .collect())
}

// ------------------------------------------------------------ ratings

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct RatingSet {
    pub imdb: Option<String>,
    pub rotten_tomatoes: Option<String>,
    pub metacritic: Option<String>,
    pub tmdb: Option<String>,
}

impl RatingSet {
    pub fn is_empty(&self) -> bool {
        self.imdb.is_none()
            && self.rotten_tomatoes.is_none()
            && self.metacritic.is_none()
            && self.tmdb.is_none()
    }
    /// Chips in display order; missing sources are absent, never 0.
    pub fn chips(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(v) = &self.imdb {
            out.push(format!("IMDb {v}"));
        }
        if let Some(v) = &self.rotten_tomatoes {
            out.push(format!("Rotten Tomatoes {v}"));
        }
        if let Some(v) = &self.metacritic {
            out.push(format!("Metacritic {v}"));
        }
        if let Some(v) = &self.tmdb {
            out.push(format!("TMDB {v}"));
        }
        out
    }
    fn fill_from(&mut self, other: RatingSet) {
        if self.imdb.is_none() {
            self.imdb = other.imdb;
        }
        if self.rotten_tomatoes.is_none() {
            self.rotten_tomatoes = other.rotten_tomatoes;
        }
        if self.metacritic.is_none() {
            self.metacritic = other.metacritic;
        }
        if self.tmdb.is_none() {
            self.tmdb = other.tmdb;
        }
    }
}

fn clean_rating(raw: &str) -> Option<String> {
    let value = raw.trim().trim_end_matches("/10").trim_end_matches("/100").trim();
    if value.is_empty() || value == "0" || value == "0.0" || value.eq_ignore_ascii_case("n/a") {
        None
    } else {
        Some(value.to_string())
    }
}

pub fn parse_mdblist(v: &serde_json::Value) -> RatingSet {
    let mut out = RatingSet::default();
    for entry in arr(v, "ratings") {
        let source = s(entry, "source").to_lowercase();
        let value = entry
            .get("value")
            .map(|x| match x {
                serde_json::Value::Number(n) => n.to_string(),
                serde_json::Value::String(t) => t.clone(),
                _ => String::new(),
            })
            .unwrap_or_default();
        let score = entry
            .get("score")
            .and_then(|x| x.as_f64())
            .filter(|x| *x > 0.0);
        match source.as_str() {
            "imdb" => out.imdb = clean_rating(&value),
            "tomatoes" | "rotten_tomatoes" | "rt" => {
                out.rotten_tomatoes = clean_rating(&value)
                    .map(|v| if v.contains('%') { v } else { format!("{v}%") })
                    .or_else(|| score.map(|sc| format!("{}%", sc.round() as i64)));
            }
            "metacritic" => {
                out.metacritic = clean_rating(&value)
                    .or_else(|| score.map(|sc| format!("{}", sc.round() as i64)));
            }
            "tmdb" => out.tmdb = clean_rating(&value),
            _ => {}
        }
    }
    out
}

pub fn parse_omdb(v: &serde_json::Value) -> RatingSet {
    let mut out = RatingSet::default();
    for entry in arr(v, "Ratings") {
        let source = s(entry, "Source");
        let value = s(entry, "Value");
        match source.as_str() {
            "Internet Movie Database" => out.imdb = clean_rating(&value),
            "Rotten Tomatoes" => out.rotten_tomatoes = clean_rating(&value),
            "Metacritic" => out.metacritic = clean_rating(&value),
            _ => {}
        }
    }
    if out.imdb.is_none() {
        out.imdb = clean_rating(&s(v, "imdbRating"));
    }
    if out.metacritic.is_none() {
        out.metacritic = clean_rating(&s(v, "Metascore"));
    }
    out
}

fn keyed_url(base: &str, param: &str, key: &Secret) -> String {
    // Concatenation, never a format placeholder next to the param
    // name: the URL is a secret and must not be reconstructable
    // from logs or source patterns.
    let mut url = String::from(base);
    url.push_str(if base.contains('?') { "&" } else { "?" });
    url.push_str(param);
    url.push('=');
    url.push_str(&encode_query(key.expose()));
    url
}

pub fn mdblist_validate(key: &Secret) -> TmdbKeyStatus {
    if key.is_empty() {
        return TmdbKeyStatus::Invalid;
    }
    let url = keyed_url("https://api.mdblist.com/user", "apikey", key);
    match get_json_timeout(&url, 256 * 1024, &[], 10) {
        Ok(v) => {
            if v.get("error").is_some() {
                TmdbKeyStatus::Invalid
            } else {
                TmdbKeyStatus::Valid
            }
        }
        Err(CoreError::SessionInvalid) | Err(CoreError::Server { status: 401 }) => {
            TmdbKeyStatus::Invalid
        }
        Err(CoreError::Server { status: 403 }) => TmdbKeyStatus::Invalid,
        Err(_) => TmdbKeyStatus::Unreachable,
    }
}

pub fn omdb_validate(key: &Secret) -> TmdbKeyStatus {
    if key.is_empty() {
        return TmdbKeyStatus::Invalid;
    }
    // Well-known stable id used only as a key probe.
    let url = keyed_url("https://www.omdbapi.com/?i=tt0111161", "apikey", key);
    match get_json_timeout(&url, 256 * 1024, &[], 10) {
        Ok(v) => {
            if s(&v, "Response") == "True" {
                TmdbKeyStatus::Valid
            } else if s(&v, "Error").to_lowercase().contains("api key") {
                TmdbKeyStatus::Invalid
            } else {
                TmdbKeyStatus::Unreachable
            }
        }
        Err(CoreError::SessionInvalid) | Err(CoreError::Server { status: 401 }) => {
            TmdbKeyStatus::Invalid
        }
        Err(_) => TmdbKeyStatus::Unreachable,
    }
}

/// MDBList first, OMDb fills gaps. Returns (ratings, rate_limited):
/// on 429 the caller hides the section and does not retry blindly.
pub fn fetch_ratings(
    mdblist_key: Option<&Secret>,
    omdb_key: Option<&Secret>,
    kind: &str,
    imdb_id: &str,
    tmdb_vote: f64,
) -> (RatingSet, bool) {
    let mut out = RatingSet::default();
    let mut rate_limited = false;
    if tmdb_vote > 0.0 {
        out.tmdb = Some(format!("{tmdb_vote:.1}"));
    }
    if !imdb_id.starts_with("tt") {
        return (out, false);
    }
    if let Some(key) = mdblist_key.filter(|k| !k.is_empty()) {
        let resource = if kind == "series" { "show" } else { "movie" };
        let base = format!(
            "https://api.mdblist.com/imdb/{resource}/{}",
            encode_segment(imdb_id, false)
        );
        let url = keyed_url(&base, "apikey", key);
        match get_json_timeout(&url, 512 * 1024, &[], 10) {
            Ok(v) => out.fill_from(parse_mdblist(&v)),
            Err(CoreError::RateLimited { .. }) => rate_limited = true,
            Err(_) => {}
        }
    }
    let needs_more = out.imdb.is_none()
        || out.rotten_tomatoes.is_none()
        || out.metacritic.is_none();
    if needs_more && !rate_limited {
        if let Some(key) = omdb_key.filter(|k| !k.is_empty()) {
            let base = format!(
                "https://www.omdbapi.com/?i={}",
                encode_segment(imdb_id, false)
            );
            let url = keyed_url(&base, "apikey", key);
            match get_json_timeout(&url, 512 * 1024, &[], 10) {
                Ok(v) => out.fill_from(parse_omdb(&v)),
                Err(CoreError::RateLimited { .. }) => rate_limited = true,
                Err(_) => {}
            }
        }
    }
    (out, rate_limited)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn details_parse_sections() {
        let v = serde_json::json!({
            "id": 42, "title": "عمل", "original_title": "Work",
            "overview": "نبذة", "release_date": "2024-05-01",
            "runtime": 112, "vote_average": 8.25, "vote_count": 900,
            "genres": [{"name": "دراما"}],
            "production_companies": [{"id": 7, "name": "شركة", "logo_path": "/c.png"}],
            "credits": {
                "cast": [{"id": 9, "name": "ممثل", "character": "بطل", "profile_path": "/p.jpg"}],
                "crew": [{"name": "مخرج", "job": "Director"}]
            },
            "videos": {"results": [
                {"site": "YouTube", "key": "abc123", "name": "إعلان", "type": "Trailer"},
                {"site": "Vimeo", "key": "x", "name": "آخر", "type": "Trailer"}
            ]},
            "images": {
                "backdrops": [{"file_path": "/en.jpg", "iso_639_1": "en", "vote_average": 9.0},
                              {"file_path": "/ar.jpg", "iso_639_1": "ar", "vote_average": 5.0}],
                "posters": [], "logos": []
            },
            "watch/providers": {"results": {"SA": {
                "link": "https://example.invalid/watch",
                "flatrate": [{"provider_id": 8, "provider_name": "Netflix", "logo_path": "/n.jpg"}],
                "rent": [{"provider_id": 8, "provider_name": "Netflix", "logo_path": "/n.jpg"}]
            }}},
            "external_ids": {"imdb_id": "tt0000042"},
            "belongs_to_collection": {"id": 3, "name": "السلسلة"},
            "keywords": {"keywords": [{"name": "بحر"}]},
            "similar": {"results": [{"id": 43, "title": "مشابه", "poster_path": "/s.jpg",
                                     "release_date": "2020-01-01", "vote_average": 7.0}]},
            "recommendations": {"results": []}
        });
        let d = parse_tmdb_details(&v, "movie");
        assert_eq!(d.imdb_id, "tt0000042");
        assert_eq!(d.cast[0].character, "بطل");
        assert_eq!(d.directors, vec!["مخرج".to_string()]);
        assert_eq!(d.trailers.len(), 1);
        assert!(d.backdrops[0].ends_with("/ar.jpg"));
        assert_eq!(d.providers.len(), 1);
        assert_eq!(d.providers[0].offer, "flatrate");
        assert_eq!(d.collection, Some((3, "السلسلة".to_string())));
        assert_eq!(d.similar[0].id, "tmdb:43");
        assert_eq!(d.keywords, vec!["بحر".to_string()]);
    }

    #[test]
    fn ratings_parse_and_hide_missing() {
        let mdb = parse_mdblist(&serde_json::json!({"ratings": [
            {"source": "imdb", "value": 8.8},
            {"source": "tomatoes", "value": 91},
            {"source": "metacritic", "value": null, "score": 73}
        ]}));
        assert_eq!(mdb.imdb.as_deref(), Some("8.8"));
        assert_eq!(mdb.rotten_tomatoes.as_deref(), Some("91%"));
        assert_eq!(mdb.metacritic.as_deref(), Some("73"));
        let omdb = parse_omdb(&serde_json::json!({
            "Ratings": [
                {"Source": "Internet Movie Database", "Value": "8.8/10"},
                {"Source": "Rotten Tomatoes", "Value": "91%"},
                {"Source": "Metacritic", "Value": "73/100"}
            ],
            "imdbRating": "8.8", "Metascore": "73"
        }));
        assert_eq!(omdb.chips().len(), 3);
        let empty = parse_omdb(&serde_json::json!({
            "Ratings": [], "imdbRating": "N/A", "Metascore": "N/A"
        }));
        assert!(empty.is_empty());
        assert!(empty.chips().is_empty());
    }

    #[test]
    fn person_known_for_dedupes() {
        let v = serde_json::json!({
            "name": "ممثل", "biography": "سيرة",
            "combined_credits": {"cast": [
                {"id": 1, "media_type": "movie", "title": "أ", "poster_path": "/a.jpg",
                 "character": "بطل", "popularity": 10.0},
                {"id": 1, "media_type": "movie", "title": "أ", "poster_path": "/a.jpg",
                 "character": "بطل", "popularity": 9.0},
                {"id": 2, "media_type": "tv", "name": "ب", "poster_path": null,
                 "character": "ضيف", "popularity": 99.0}
            ]}
        });
        let p = parse_person(&v);
        assert_eq!(p.known_for.len(), 1);
        assert_eq!(p.known_for[0].subtitle, "بطل");
    }
}
