pub use crate::prelude::*;
use base64::prelude::*;
use std::collections::VecDeque;

/// Venue filter applied as balloons are fetched. Cheaply cloned. An empty
/// `locations` list means "no constraint" (everything passes).
///
/// We filter on the balloon's `location` (the physical venue, e.g.
/// "Karlsruhe Institute of Technology") rather than affiliation: a team's
/// affiliation says where it is *from*, not where it is *sitting*, and at
/// this contest those diverge (a KIT-affiliated team seated elsewhere, and
/// a non-KIT team seated at KIT). The printer should serve whoever is in
/// the room, so location is the correct key.
#[derive(Clone, Debug, Default)]
pub struct LocationFilter {
    /// Exact, case-sensitive location names to keep (e.g.
    /// "Karlsruhe Institute of Technology").
    pub locations: Vec<String>,
}

impl LocationFilter {
    /// True if this filter imposes no constraint (everything passes).
    pub fn is_noop(&self) -> bool {
        self.locations.is_empty()
    }

    /// Decide whether `balloon` should be kept (printed) under this filter.
    ///
    /// - An empty filter keeps every balloon.
    /// - Otherwise keep iff the balloon's `location` exactly (case-
    ///   sensitively) matches one of the configured venue names.
    /// - A balloon with no `location` is dropped when a filter is active:
    ///   it can't be confirmed to be at this venue, so we leave it on
    ///   DomJudge rather than print a balloon for someone who may be
    ///   sitting elsewhere.
    pub fn keep(&self, balloon: &Balloon) -> bool {
        if self.is_noop() {
            return true;
        }
        match balloon.location.as_deref() {
            Some(loc) => self.locations.iter().any(|want| want == loc),
            None => false,
        }
    }
}

pub struct DomJudgeRunner {
    cl: reqwest::Client,
    buf: VecDeque<Balloon>,
    filter: LocationFilter,
    balloon_api: Url,
    /// Contest start as a Unix epoch (seconds). Used to render a
    /// contest-relative solve time on the receipt. `None` if the contest
    /// metadata couldn't be fetched/parsed — the receipt then omits the
    /// solve time rather than printing something misleading.
    contest_start: Option<f64>,
}

/// Minimal contest metadata: we only need the start time.
#[derive(Deserialize)]
struct ContestInfo {
    start_time: Option<String>,
}

/// Parse an RFC3339 timestamp like `2025-11-30T09:00:00+00:00` (or with a
/// `Z` suffix, or a fractional second) into a Unix epoch in seconds.
/// Returns `None` on any shape we don't recognize — the caller treats
/// that as "solve time unavailable". We hand-roll this to avoid taking a
/// chrono dependency for a single timestamp.
pub fn rfc3339_to_epoch(s: &str) -> Option<f64> {
    // Split date and time at 'T'.
    let (date, rest) = s.split_once('T')?;
    let mut y = date.splitn(3, '-');
    let year: i64 = y.next()?.parse().ok()?;
    let month: i64 = y.next()?.parse().ok()?;
    let day: i64 = y.next()?.parse().ok()?;

    // Separate the time-of-day from the timezone designator.
    let (time_part, tz_secs) = if let Some(p) = rest.strip_suffix('Z') {
        (p, 0i64)
    } else if let Some(idx) = rest.rfind(['+', '-']) {
        // Guard: the '-' could belong to a negative offset only after the
        // time; RFC3339 time-of-day has no '-', so rfind is safe here.
        let (t, off) = rest.split_at(idx);
        let sign = if off.starts_with('-') { -1 } else { 1 };
        let off = &off[1..];
        let (oh, om) = off.split_once(':')?;
        let off_secs = oh.parse::<i64>().ok()? * 3600 + om.parse::<i64>().ok()? * 60;
        (t, sign * off_secs)
    } else {
        (rest, 0i64)
    };

    let mut hms = time_part.splitn(3, ':');
    let hour: i64 = hms.next()?.parse().ok()?;
    let minute: i64 = hms.next()?.parse().ok()?;
    let sec_field = hms.next()?;
    // Seconds may carry a fractional part.
    let second: f64 = sec_field.parse().ok()?;

    // Days since the Unix epoch (1970-01-01) using a civil-date algorithm
    // (Howard Hinnant's days_from_civil).
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as i64; // [0, 399]
    let doy = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy; // [0, 146096]
    let days = era * 146097 + doe - 719468;

    let epoch = days * 86400 + hour * 3600 + minute * 60;
    Some(epoch as f64 + second - tz_secs as f64)
}

impl DomJudgeRunner {
    pub async fn new<S0, S1, S2>(
        url: Url,
        cid: S0,
        user: S1,
        passwd: S2,
        filter: LocationFilter,
    ) -> Result<Self>
    where
        S0: AsRef<str>,
        S1: AsRef<str>,
        S2: AsRef<str>,
    {
        use reqwest::header;
        let cred = user.as_ref().to_owned() + ":" + passwd.as_ref();
        let auth = "Basic ".to_owned() + &BASE64_STANDARD.encode(cred.as_bytes());
        // Use `unwrap` because base64 can't contain invalid bytes.
        let mut auth_value = header::HeaderValue::from_str(&auth).unwrap();
        auth_value.set_sensitive(true);
        let mut headers = header::HeaderMap::new();
        headers.insert(header::AUTHORIZATION, auth_value);

        let cl = reqwest::Client::builder()
            .default_headers(headers)
            .build()
            .map_err(Error::HttpError)?;

        let path = format!("api/v4/contests/{}/balloons?todo=true", cid.as_ref());
        // Use `unwrap` because path can't contain invalid bytes.
        let balloon_api = url.join(&path).unwrap();

        // Fetch the contest start so we can render contest-relative solve
        // times. Best-effort: a failure here just means the receipt omits
        // the solve time; it must not stop the printer from starting.
        let contest_path = format!("api/v4/contests/{}", cid.as_ref());
        let contest_api = url.join(&contest_path).unwrap();
        let contest_start = match cl.get(contest_api).send().await {
            Ok(resp) => match resp.json::<ContestInfo>().await {
                Ok(info) => info.start_time.as_deref().and_then(rfc3339_to_epoch),
                Err(e) => {
                    tracing::warn!(error = %e, "cannot parse contest info; solve time will be omitted");
                    None
                }
            },
            Err(e) => {
                tracing::warn!(error = %e, "cannot fetch contest info; solve time will be omitted");
                None
            }
        };

        if !filter.is_noop() {
            tracing::info!(?filter, "location filter active; non-matching balloons will be left on DomJudge");
        }

        Ok(Self {
            cl,
            balloon_api,
            buf: VecDeque::new(),
            filter,
            contest_start,
        })
    }

    /// Contest start as a Unix epoch (seconds), if known.
    pub fn contest_start(&self) -> Option<f64> {
        self.contest_start
    }

    pub async fn get_balloon(&mut self) -> Result<Option<Balloon>> {
        if self.buf.is_empty() {
            let r = self
                .cl
                .get(self.balloon_api.clone())
                .send()
                .await
                .map_err(Error::HttpError)?;
            let r = r.json::<Vec<Balloon>>().await.map_err(Error::HttpError)?;
            // Drop balloons that don't match the affiliation filter before
            // they enter the pipeline, so they are never journaled, printed,
            // or acked — they simply stay `todo=true` on DomJudge for another
            // printer/operator to handle.
            for b in r {
                if self.filter.keep(&b) {
                    self.buf.push_back(b);
                } else {
                    tracing::debug!(
                        balloon_id = b.balloonid,
                        team = %b.team,
                        location = ?b.location,
                        "filtered out balloon (location mismatch)"
                    );
                }
            }
        }
        Ok(self.buf.pop_front())
    }

    pub async fn done_balloon(&mut self, id: usize) -> Result<()> {
        // Use `unwrap` because path can't contain invalid bytes.
        // Note that "balloons" is not a typo here: "a/b".join("c")
        // gives "a/c", not "a/b/c".
        let url = self
            .balloon_api
            .join(&format!("balloons/{}/done", id))
            .unwrap();
        self.cl.post(url).send().await.map_err(Error::HttpError)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{LocationFilter, rfc3339_to_epoch};
    use crate::Balloon;
    use std::collections::HashMap;

    const KIT: &str = "Karlsruhe Institute of Technology";

    fn balloon_at(location: Option<&str>) -> Balloon {
        Balloon {
            problem: "L".to_string(),
            team: "t1167: Vitruvius".to_string(),
            location: location.map(|s| s.to_string()),
            // Affiliation is deliberately a non-KIT value to prove the
            // filter keys on location, not affiliation.
            affiliation: Some("RWTH".to_string()),
            affiliationid: None,
            total: HashMap::new(),
            balloonid: 5138,
            time: None,
        }
    }

    #[test]
    fn empty_filter_keeps_everything() {
        let f = LocationFilter::default();
        assert!(f.is_noop());
        assert!(f.keep(&balloon_at(Some("Universität Passau"))));
        assert!(f.keep(&balloon_at(None)));
    }

    #[test]
    fn keeps_listed_locations_exactly() {
        let f = LocationFilter {
            locations: vec![KIT.to_string()],
        };
        // Kept on location regardless of the non-KIT affiliation above.
        assert!(f.keep(&balloon_at(Some(KIT))));
    }

    #[test]
    fn drops_other_locations() {
        let f = LocationFilter {
            locations: vec![KIT.to_string()],
        };
        assert!(!f.keep(&balloon_at(Some("Friedrich-Alexander-Universität Erlangen-Nürnberg"))));
        assert!(!f.keep(&balloon_at(Some("RWTH Aachen"))));
    }

    #[test]
    fn match_is_case_sensitive() {
        let f = LocationFilter {
            locations: vec![KIT.to_string()],
        };
        assert!(!f.keep(&balloon_at(Some("karlsruhe institute of technology"))));
    }

    #[test]
    fn missing_location_is_dropped_when_filtering() {
        let f = LocationFilter {
            locations: vec![KIT.to_string()],
        };
        assert!(!f.keep(&balloon_at(None)));
    }

    #[test]
    fn parses_utc_offset() {
        // 2025-11-30T09:00:00+00:00 == 1764493200 (verified independently)
        let e = rfc3339_to_epoch("2025-11-30T09:00:00+00:00").unwrap();
        assert_eq!(e as i64, 1764493200);
    }

    #[test]
    fn parses_z_suffix() {
        let a = rfc3339_to_epoch("2025-11-30T09:00:00Z").unwrap();
        let b = rfc3339_to_epoch("2025-11-30T09:00:00+00:00").unwrap();
        assert_eq!(a as i64, b as i64);
    }

    #[test]
    fn applies_nonzero_offset() {
        // +02:00 means the same wall clock is 2h *earlier* in UTC.
        let utc = rfc3339_to_epoch("2025-11-30T11:00:00Z").unwrap();
        let plus2 = rfc3339_to_epoch("2025-11-30T13:00:00+02:00").unwrap();
        assert_eq!(utc as i64, plus2 as i64);
    }

    #[test]
    fn keeps_fractional_seconds() {
        let e = rfc3339_to_epoch("2025-11-30T09:00:00.5Z").unwrap();
        assert!((e - 1764493200.5).abs() < 1e-6);
    }

    #[test]
    fn rejects_garbage() {
        assert!(rfc3339_to_epoch("not a date").is_none());
        assert!(rfc3339_to_epoch("2025-11-30").is_none());
    }
}
