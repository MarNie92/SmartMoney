//! Pairs the same match on both platforms. Pure, no I/O.
//!
//! A wrong pair looks like a large riskless profit, so anything ambiguous
//! is dropped rather than guessed.

/// One purchasable outcome of a Polymarket match.
#[derive(Debug, Clone, PartialEq)]
pub struct PolyOutcome {
    pub label: String,
    pub condition_id: String,
    /// Token that pays when the outcome happens, and its index.
    pub yes_token: String,
    pub yes_index: usize,
    /// Token that pays when it does not.
    pub no_token: String,
    pub fee_rate: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PolyGame {
    pub slug: String,
    pub title: String,
    pub start: i64,
    /// Both teams, in slug order.
    pub teams: Vec<PolyOutcome>,
    pub draw: Option<PolyOutcome>,
    pub rules: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct KalshiMarket {
    pub ticker: String,
    pub label: String,
    pub fee_multiplier: f64,
    pub rules: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct KalshiGame {
    pub event: String,
    pub title: String,
    pub start: i64,
    /// Milestone type, e.g. "tennis_tournament_singles".
    pub kind: String,
    pub league: String,
    pub women: bool,
    pub teams: Vec<KalshiMarket>,
    pub tie: Option<KalshiMarket>,
}

/// The same proposition on both platforms.
#[derive(Debug, Clone, PartialEq)]
pub struct Proposition {
    pub poly: PolyOutcome,
    pub kalshi: KalshiMarket,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pair {
    pub slug: String,
    pub event: String,
    pub title: String,
    pub kalshi_title: String,
    pub league: String,
    pub start: i64,
    pub props: Vec<Proposition>,
    pub poly_rules: String,
}

#[derive(Debug, Default)]
pub struct Matching {
    pub pairs: Vec<Pair>,
    pub ambiguous: Vec<String>,
    pub unmatched: Vec<String>,
}

const START_TOLERANCE: i64 = 45 * 60;
/// Tennis courts run late; a player has one match at a time.
const TENNIS_TOLERANCE: i64 = 6 * 3600;

/// Leagues whose series is known. Keeps men and women, and teams of one
/// city in different sports, apart.
const SERIES: &[(&str, &str)] = &[
    ("nba", "KXNBAGAME"),
    ("wnba", "KXWNBAGAME"),
    ("nfl", "KXNFLGAME"),
    ("nhl", "KXNHLGAME"),
    ("ahl", "KXAHLGAME"),
    ("khl", "KXKHLGAME"),
    ("mlb", "KXMLBGAME"),
    ("cbb", "KXNCAAMBGAME"),
    ("cwbb", "KXNCAAWBGAME"),
    ("cfb", "KXNCAAFGAME"),
];

/// Leagues where Polymarket only names the nickname ("Spurs") and Kalshi
/// only the city, but both use the same team codes.
const CODE_LEAGUES: &[&str] = &["nba", "nfl", "wnba", "mlb", "nhl"];

fn fold(c: char) -> char {
    match c {
        'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
        'é' | 'è' | 'ê' | 'ë' | 'ē' | 'ė' | 'ę' | 'ě' => 'e',
        'í' | 'ì' | 'î' | 'ï' | 'ī' | 'ı' => 'i',
        'ó' | 'ò' | 'ô' | 'ö' | 'õ' | 'ø' | 'ō' | 'ő' => 'o',
        'ú' | 'ù' | 'û' | 'ü' | 'ū' | 'ů' | 'ű' => 'u',
        'ç' | 'ć' | 'č' => 'c',
        'ñ' | 'ń' | 'ň' => 'n',
        'š' | 'ś' | 'ş' | 'ș' => 's',
        'ž' | 'ź' | 'ż' => 'z',
        'ý' | 'ÿ' => 'y',
        'ğ' => 'g',
        'ł' => 'l',
        'ř' => 'r',
        'ť' | 'ţ' | 'ț' => 't',
        'ď' | 'đ' => 'd',
        _ => c,
    }
}

/// Lower-case words without club suffixes, abbreviations written out.
pub fn words(name: &str) -> Vec<String> {
    let lower: String = name
        .to_lowercase()
        .chars()
        .filter(|c| !matches!(c, '\'' | '’' | '‘' | '.' | '\u{307}'))
        .map(fold)
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    let raw: Vec<&str> = lower.split_whitespace().collect();
    let mut out = Vec::new();
    for (i, w) in raw.iter().enumerate() {
        let full: &[&str] = match *w {
            "fc" | "afc" | "cf" | "sc" | "ac" | "the" | "of" | "de" | "club" | "w" | "women"
            | "esports" | "gaming" | "team" => &[],
            // "Utah St." is a state school, "St. Thomas" is a saint.
            "st" if i > 0 => &["state"],
            "st" => &["saint"],
            "umass" => &["massachusetts"],
            "unc" => &["north", "carolina"],
            "uncw" => &["north", "carolina", "wilmington"],
            "uncg" => &["north", "carolina", "greensboro"],
            "csun" => &["cal", "state", "northridge"],
            "siue" => &["siu", "edwardsville"],
            "utd" => &["united"],
            other => {
                out.push(other.to_owned());
                continue;
            }
        };
        out.extend(full.iter().map(|s| (*s).to_owned()));
    }
    out
}

/// Youth and reserve sides must carry the same marker on both platforms.
fn squad_marker(words: &[String]) -> Option<&String> {
    words.iter().find(|w| {
        matches!(w.as_str(), "ii" | "b" | "reserves" | "youth")
            || (w.len() == 3 && w.starts_with('u') && w[1..].chars().all(|c| c.is_ascii_digit()))
    })
}

/// Share of the shorter name's words that the longer name contains.
pub fn name_score(a: &str, b: &str) -> f64 {
    let (a, b) = (words(a), words(b));
    if a.is_empty() || b.is_empty() || squad_marker(&a) != squad_marker(&b) {
        return 0.0;
    }
    let (short, long) = if a.len() <= b.len() {
        (&a, &b)
    } else {
        (&b, &a)
    };
    let hits = short.iter().filter(|w| long.contains(w)).count();
    hits as f64 / short.len() as f64
}

fn is_women(game: &PolyGame) -> bool {
    let title = game.title.to_lowercase();
    title.contains("(w)") || title.contains("women") || game.slug.starts_with("wnba-")
}

fn codes_match(poly: &PolyGame, kalshi: &KalshiGame, swapped: bool) -> bool {
    let mut parts = poly.slug.split('-');
    let league = parts.next().unwrap_or_default();
    if !CODE_LEAGUES.contains(&league) {
        return false;
    }
    let codes = [parts.next(), parts.next()];
    (0..2).all(|i| {
        let k = &kalshi.teams[if swapped { 1 - i } else { i }].ticker;
        k.rsplit('-')
            .next()
            .zip(codes[i])
            .is_some_and(|(k, p)| k.eq_ignore_ascii_case(p))
    })
}

/// Score of the better orientation and whether Kalshi lists the teams the
/// other way round. `None` when this cannot be the same match.
fn fit(poly: &PolyGame, kalshi: &KalshiGame) -> Option<(f64, bool)> {
    if poly.teams.len() != 2
        || kalshi.teams.len() != 2
        || poly.draw.is_some() != kalshi.tie.is_some()
    {
        return None;
    }
    let league = poly.slug.split('-').next().unwrap_or_default();
    let series = kalshi.event.split('-').next().unwrap_or_default();
    let tennis = kalshi.kind.starts_with("tennis");
    match SERIES.iter().find(|(l, _)| *l == league) {
        Some((_, s)) if *s != series => return None,
        Some(_) => {}
        None if SERIES.iter().any(|(_, s)| *s == series) => return None,
        None if !tennis && is_women(poly) != kalshi.women => return None,
        None => {}
    }
    let tolerance = if tennis {
        TENNIS_TOLERANCE
    } else {
        START_TOLERANCE
    };
    if (poly.start - kalshi.start).abs() > tolerance {
        return None;
    }
    let orient = |swapped: bool| {
        if codes_match(poly, kalshi, swapped) {
            return 1.0;
        }
        let k = |i: usize| &kalshi.teams[if swapped { 1 - i } else { i }].label;
        let (a, b) = (
            name_score(&poly.teams[0].label, k(0)),
            name_score(&poly.teams[1].label, k(1)),
        );
        // One team must be recognised completely, the other at least half.
        if a.max(b) >= 0.999 && a.min(b) >= 0.5 {
            (a + b) / 2.0
        } else {
            0.0
        }
    };
    let (same, swapped) = (orient(false), orient(true));
    ((same - swapped).abs() > 1e-9).then(|| (same.max(swapped), swapped > same))
}

fn build(poly: &PolyGame, kalshi: &KalshiGame, swapped: bool) -> Pair {
    let mut props: Vec<Proposition> = (0..2)
        .map(|i| Proposition {
            poly: poly.teams[i].clone(),
            kalshi: kalshi.teams[if swapped { 1 - i } else { i }].clone(),
        })
        .collect();
    if let (Some(p), Some(k)) = (&poly.draw, &kalshi.tie) {
        props.push(Proposition {
            poly: p.clone(),
            kalshi: k.clone(),
        });
    }
    Pair {
        slug: poly.slug.clone(),
        event: kalshi.event.clone(),
        title: poly.title.clone(),
        kalshi_title: kalshi.title.clone(),
        league: kalshi.league.clone(),
        start: poly.start,
        props,
        poly_rules: poly.rules.clone(),
    }
}

/// Pair every Polymarket match with its only best Kalshi candidate. A
/// Kalshi match claimed twice is dropped on both sides.
pub fn pair_games(poly: &[PolyGame], kalshi: &[KalshiGame]) -> Matching {
    let mut out = Matching::default();
    let mut found: Vec<(usize, usize, bool)> = Vec::new();
    for (pi, p) in poly.iter().enumerate() {
        let mut fits: Vec<(f64, usize, bool)> = kalshi
            .iter()
            .enumerate()
            .filter_map(|(ki, k)| fit(p, k).map(|(score, swapped)| (score, ki, swapped)))
            .collect();
        fits.sort_by(|a, b| b.0.total_cmp(&a.0));
        match fits.as_slice() {
            [] => out.unmatched.push(p.slug.clone()),
            [a, b, ..] if a.0 - b.0 < 1e-9 => out.ambiguous.push(p.slug.clone()),
            [a, ..] => found.push((pi, a.1, a.2)),
        }
    }
    for (pi, ki, swapped) in &found {
        if found.iter().filter(|f| f.1 == *ki).count() > 1 {
            out.ambiguous.push(poly[*pi].slug.clone());
        } else {
            out.pairs.push(build(&poly[*pi], &kalshi[*ki], *swapped));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(label: &str) -> PolyOutcome {
        PolyOutcome {
            label: label.into(),
            condition_id: "0x1".into(),
            yes_token: format!("{label}-yes"),
            yes_index: 0,
            no_token: format!("{label}-no"),
            fee_rate: 0.05,
        }
    }

    fn poly(slug: &str, title: &str, a: &str, b: &str, draw: bool) -> PolyGame {
        PolyGame {
            slug: slug.into(),
            title: title.into(),
            start: 1_000_000,
            teams: vec![outcome(a), outcome(b)],
            draw: draw.then(|| outcome("Draw")),
            rules: String::new(),
        }
    }

    fn kalshi(event: &str, a: (&str, &str), b: (&str, &str), tie: bool) -> KalshiGame {
        let m = |(code, label): (&str, &str)| KalshiMarket {
            ticker: format!("{event}-{code}"),
            label: label.into(),
            fee_multiplier: 1.0,
            rules: String::new(),
        };
        KalshiGame {
            event: event.into(),
            title: String::new(),
            start: 1_000_000,
            kind: "basketball_game".into(),
            league: String::new(),
            women: false,
            teams: vec![m(a), m(b)],
            tie: tie.then(|| m(("TIE", "Tie"))),
        }
    }

    #[test]
    fn names_are_normalised() {
        assert_eq!(words("Utah St."), ["utah", "state"]);
        assert_eq!(words("St. Thomas"), ["saint", "thomas"]);
        assert_eq!(words("Saint Peter's"), ["saint", "peters"]);
        assert_eq!(words("Leeds United FC"), ["leeds", "united"]);
        assert_eq!(name_score("Körfez Basket", "Korfez"), 1.0);
        assert_eq!(name_score("Ajax", "Ajax U21"), 0.0);
        assert_eq!(name_score("UNC Wilmington", "UNCW Seahawks"), 1.0);
    }

    #[test]
    fn orientation_follows_the_names() {
        let p = poly(
            "cbb-a-b-2027-01-02",
            "x",
            "Utah State Aggies",
            "Iowa Hawkeyes",
            false,
        );
        let k = kalshi(
            "KXNCAAMBGAME-1",
            ("IOWA", "Iowa"),
            ("USU", "Utah St."),
            false,
        );
        let m = pair_games(&[p], &[k]);
        assert_eq!(m.pairs.len(), 1);
        assert_eq!(m.pairs[0].props[0].kalshi.label, "Utah St.");
        assert_eq!(m.pairs[0].props[1].kalshi.label, "Iowa");
    }

    #[test]
    fn nicknames_match_by_team_code() {
        let p = poly("nba-sas-was-2027-01-01", "x", "Spurs", "Wizards", false);
        let k = kalshi(
            "KXNBAGAME-1",
            ("WAS", "Washington"),
            ("SAS", "San Antonio"),
            false,
        );
        let m = pair_games(&[p], &[k]);
        assert_eq!(m.pairs[0].props[0].kalshi.ticker, "KXNBAGAME-1-SAS");
    }

    #[test]
    fn men_and_women_are_kept_apart() {
        let p = poly(
            "cwbb-navy-buck-2027-01-02",
            "Navy Midshipmen vs. Bucknell Bison (W)",
            "Navy Midshipmen",
            "Bucknell Bison",
            false,
        );
        let men = kalshi(
            "KXNCAAMBGAME-1",
            ("NAVY", "Navy"),
            ("BUCK", "Bucknell"),
            false,
        );
        let women = kalshi(
            "KXNCAAWBGAME-1",
            ("NAVY", "Navy"),
            ("BUCK", "Bucknell"),
            false,
        );
        assert!(
            pair_games(std::slice::from_ref(&p), std::slice::from_ref(&men))
                .pairs
                .is_empty()
        );
        let m = pair_games(&[p], &[men, women]);
        assert_eq!(m.pairs[0].event, "KXNCAAWBGAME-1");
    }

    #[test]
    fn draw_structure_time_and_opponent_must_agree() {
        let p = poly(
            "epl-a-b-2027-01-02",
            "x",
            "Leeds United FC",
            "Everton FC",
            true,
        );
        let good = kalshi(
            "KXEPLGAME-1",
            ("LEE", "Leeds United"),
            ("EVE", "Everton"),
            true,
        );
        assert_eq!(
            pair_games(std::slice::from_ref(&p), std::slice::from_ref(&good)).pairs[0]
                .props
                .len(),
            3
        );
        let no_tie = kalshi(
            "KXEPLGAME-1",
            ("LEE", "Leeds United"),
            ("EVE", "Everton"),
            false,
        );
        assert!(pair_games(std::slice::from_ref(&p), &[no_tie])
            .pairs
            .is_empty());
        let other = kalshi(
            "KXEPLGAME-2",
            ("LEE", "Leeds United"),
            ("ARS", "Arsenal"),
            true,
        );
        assert!(pair_games(std::slice::from_ref(&p), &[other])
            .pairs
            .is_empty());
        let mut late = good;
        late.start += 2 * 3600;
        assert!(pair_games(&[p], &[late]).pairs.is_empty());
    }

    #[test]
    fn ambiguity_is_dropped_not_guessed() {
        let p = poly(
            "x-a-b-2027-01-02",
            "x",
            "Boston Reds",
            "Chicago Blues",
            false,
        );
        let one = kalshi("KXAAGAME-1", ("B", "Boston"), ("C", "Chicago"), false);
        let two = kalshi("KXBBGAME-1", ("B", "Boston"), ("C", "Chicago"), false);
        let m = pair_games(std::slice::from_ref(&p), &[one.clone(), two]);
        assert!(m.pairs.is_empty());
        assert_eq!(m.ambiguous.len(), 1);
        // Two Polymarket matches claiming one Kalshi match: neither counts.
        let m = pair_games(&[p.clone(), p], &[one]);
        assert!(m.pairs.is_empty());
        assert_eq!(m.ambiguous.len(), 2);
    }
}
