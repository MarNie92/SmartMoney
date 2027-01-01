//! Which outcomes of one match always pay at least $1 together.
//!
//! Every market is turned into a rule over the final result. All results the
//! rules can tell apart are enumerated; a set is proven when at least one of
//! its outcomes pays in full in every single one of them.

use crate::market::Market;
use std::collections::{BTreeMap, HashSet};

/// Leagues in which the side with more points wins. Soccer and esports are
/// recognised by their own markets; everything else is left out.
const SCORE_LEAGUES: [&str; 9] = [
    "nba",
    "wnba",
    "cbb",
    "cwbb",
    "nfl",
    "cfb",
    "nhl",
    "mlb",
    "euroleague",
];
/// Basketball leagues without an own name, e.g. `bkcba`.
const BASKETBALL: &str = "bk";
/// Of these a full game cannot end level.
const NO_DRAW: [&str; 7] = ["nba", "wnba", "cbb", "cwbb", "cfb", "nhl", "mlb"];

/// Player and team numbers that only have thresholds.
const STATISTICS: [&str; 15] = [
    "points",
    "rebounds",
    "assists",
    "threes",
    "steals",
    "blocks",
    "receiving_yards",
    "rushing_yards",
    "passing_yards",
    "receptions",
    "longest_reception",
    "passing_touchdowns",
    "team_touchdowns",
    "soccer_first_half_total_corners",
    "soccer_second_half_total_corners",
];

/// Two or three outcomes, each as `2 * market + outcome`.
pub type Legs = [u16; 3];
pub const NO_LEG: u16 = u16::MAX;

/// Markets decided by the same numbers. Different groups are never combined.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Group {
    /// Points of both sides in one period.
    Score(Period),
    /// Goals of both halves and the first scorer's side, together.
    Soccer,
    Corners,
    /// Maps won by both sides of a best-of-n series.
    Maps(usize),
    /// Goals and assists of one player.
    Goals(String),
    /// Touchdowns of one player and whether he scored the first one.
    Touchdowns(String),
    Statistic(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Period {
    Full,
    Half(u8),
    Quarter(u8),
    Third(u8),
}

/// When outcome 0 pays. Sides are 0 and 1, in the order of the title.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Rule {
    /// More than `line`, by one side or (`None`) by both together.
    Over(Option<usize>, f64),
    /// The side is ahead after adding `line`; level pays half.
    Spread(usize, f64),
    /// The side is ahead; level pays nothing.
    Win(usize),
    Level,
    BothScore,
    Exact(i32, i32),
    /// The side is ahead by `from..=to`.
    Margin(usize, i32, i32),
    /// The side scored first; `None`: nobody scored.
    First(Option<usize>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Bet {
    pub group: Group,
    pub period: Period,
    pub rule: Rule,
}

/// One possible final result. What the numbers count depends on the group.
#[derive(Debug, Clone, Default)]
struct Final {
    halves: [[i32; 2]; 2],
    first: Option<usize>,
}

impl Bet {
    /// What outcome 0 pays, in half dollars.
    fn pays(&self, end: &Final) -> u8 {
        let [h1, h2] = end.halves;
        let s = match (&self.group, self.period) {
            (Group::Soccer, Period::Half(1)) => h1,
            (Group::Soccer, Period::Half(_)) => h2,
            _ => [h1[0] + h2[0], h1[1] + h2[1]],
        };
        let lead = |side: usize| s[side] - s[1 - side];
        let yes = |b: bool| if b { 2 } else { 0 };
        let push = |x: f64| match x {
            x if x > 0.0 => 2,
            x if x < 0.0 => 0,
            _ => 1,
        };
        match self.rule {
            Rule::Over(side, line) => {
                push(f64::from(side.map_or(s[0] + s[1], |i| s[i])) - line.abs())
            }
            Rule::Spread(side, line) => push(f64::from(lead(side)) + line),
            Rule::Win(side) => yes(lead(side) > 0),
            Rule::Level => yes(lead(0) == 0),
            Rule::BothScore => yes(s[0] > 0 && s[1] > 0),
            Rule::Exact(a, b) => yes(s == [a, b]),
            Rule::Margin(side, from, to) => yes((from..=to).contains(&lead(side))),
            Rule::First(side) => yes(end.first == side),
        }
    }
}

/// What has to be known about a match to read its markets.
#[derive(Debug, Clone, PartialEq)]
pub struct Context {
    teams: [String; 2],
    league: String,
    soccer: bool,
    best_of: Option<usize>,
}

/// Lower case words without punctuation.
fn plain(s: &str) -> String {
    let words: String = s
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    words.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The two sides of "Sport: A vs. B (BO3) - Tournament".
fn sides(title: &str) -> Option<[&str; 2]> {
    let mut t = title;
    if let Some((head, _)) = t.split_once(" (BO") {
        t = head;
    } else if let Some((head, _)) = t.rsplit_once(" - ") {
        if head.contains(" vs") {
            t = head;
        }
    }
    if let Some((head, _)) = t.rsplit_once(" (").filter(|_| t.ends_with(')')) {
        t = head;
    }
    let (a, b) = t.split_once(" vs. ").or_else(|| t.split_once(" vs "))?;
    let a = a.rsplit(": ").next()?;
    (!b.contains(" vs")).then_some([a.trim(), b.trim()])
}

/// "A vs. B: Leeds 1st Half O/U 0.5" and "Leeds 2H Team Total: O/U 9.5"
/// both speak about Leeds.
fn team_of_total(question: &str) -> Option<&str> {
    let head = match question.split_once(" Team Total") {
        Some((head, _)) => head,
        None => question.split_once(" O/U")?.0,
    };
    let head = head.rsplit(": ").next()?;
    let periods = [
        " 1st Half",
        " 2nd Half",
        " 1H",
        " 2H",
        " 1Q",
        " 2Q",
        " 3Q",
        " 4Q",
        " 1P",
        " 2P",
        " 3P",
    ];
    let cut = periods.iter().find_map(|p| head.strip_suffix(p));
    Some(cut.unwrap_or(head))
}

fn split_period(kind: &str) -> (Period, &str) {
    let kind = kind.strip_prefix("soccer_").unwrap_or(kind);
    for (prefix, period) in [
        ("first_half_", Period::Half(1)),
        ("second_half_", Period::Half(2)),
        ("q1_", Period::Quarter(1)),
        ("q2_", Period::Quarter(2)),
        ("q3_", Period::Quarter(3)),
        ("q4_", Period::Quarter(4)),
        ("p1_", Period::Third(1)),
        ("p2_", Period::Third(2)),
        ("p3_", Period::Third(3)),
    ] {
        if let Some(rest) = kind.strip_prefix(prefix) {
            return (period, rest);
        }
    }
    match kind {
        "both_teams_to_score_first_half" => (Period::Half(1), "both_teams_to_score"),
        "halftime_result" => (Period::Half(1), "halftime_result"),
        _ => (Period::Full, kind),
    }
}

/// Thresholds of one number of one player or team.
fn statistic(m: &Market) -> Option<Bet> {
    let name = m.question.split_once(": ").map(|(n, _)| n.to_owned());
    let (group, rule) = match m.kind.as_str() {
        "soccer_anytime_goalscorer" => (Group::Goals(name?), Rule::Over(Some(0), 0.5)),
        "soccer_player_goals" => (Group::Goals(name?), Rule::Over(Some(0), m.line)),
        "soccer_player_goals_plus_assists" => (Group::Goals(name?), Rule::Over(None, m.line)),
        "anytime_touchdowns" => (Group::Touchdowns(name?), Rule::Over(Some(0), 0.5)),
        "two_plus_touchdowns" => (Group::Touchdowns(name?), Rule::Over(Some(0), 1.5)),
        "first_touchdowns" => {
            let player = m
                .question
                .strip_prefix("Will ")?
                .strip_suffix(" score the first touchdown?")?;
            (Group::Touchdowns(player.to_owned()), Rule::First(Some(0)))
        }
        kind if STATISTICS.contains(&kind) => (
            Group::Statistic(format!("{kind}: {}", name?)),
            Rule::Over(Some(0), m.line),
        ),
        _ => return None,
    };
    Some(Bet {
        group,
        period: Period::Full,
        rule,
    })
}

impl Context {
    pub fn new<'a>(
        key: &str,
        title: &str,
        mut markets: impl Iterator<Item = &'a Market>,
    ) -> Option<Self> {
        let [a, b] = sides(title)?;
        let best_of = title
            .split_once("(BO")
            .and_then(|(_, rest)| rest.split(')').next()?.parse().ok());
        Some(Self {
            teams: [a.to_owned(), b.to_owned()],
            league: key.split('-').next()?.to_owned(),
            soccer: markets
                .any(|m| m.kind.starts_with("soccer_") || m.question.ends_with("end in a draw?")),
            best_of,
        })
    }

    pub fn title(&self) -> String {
        self.teams.join(" vs. ")
    }

    /// Whether a full game can end level.
    pub fn draw_possible(&self) -> bool {
        !NO_DRAW.contains(&self.league.as_str())
    }

    /// The side a name belongs to: the same name, or the only one it is a
    /// part of (or that is a part of it).
    fn side(&self, name: &str) -> Option<usize> {
        let (n, teams) = (plain(name), self.teams.each_ref().map(|t| plain(t)));
        if n.is_empty() || teams[0] == teams[1] {
            return None;
        }
        if let Some(i) = teams.iter().position(|t| *t == n) {
            return Some(i);
        }
        let part = |t: &String| t.contains(&n) || n.contains(t.as_str());
        match (part(&teams[0]), part(&teams[1])) {
            (true, false) => Some(0),
            (false, true) => Some(1),
            _ => None,
        }
    }

    /// The rule of a market, or `None` if anything about it is unclear.
    pub fn classify(&self, m: &Market) -> Option<Bet> {
        let first = m.outcomes[0].as_str();
        let yes_no = first == "Yes" && m.outcomes[1] == "No";
        let over_under = first == "Over" && m.outcomes[1] == "Under";
        if let Some(n) = self.best_of {
            return self.series(n, m);
        }
        if let Some(bet) = statistic(m) {
            return (yes_no || over_under).then_some(bet);
        }
        let (period, kind) = split_period(&m.kind);
        let q = m.question.as_str();
        let handicap = || {
            q.ends_with(&format!("{first} ({:+})", m.line))
                .then_some(())
        };
        let rule = match kind {
            "totals" if over_under => Rule::Over(None, m.line),
            "team_totals" if over_under => Rule::Over(Some(self.side(team_of_total(q)?)?), m.line),
            "total_corners" if over_under => Rule::Over(None, m.line),
            "team_total_corners" if over_under => {
                Rule::Over(Some(self.side(team_of_total(q)?)?), m.line)
            }
            "spreads" => {
                handicap()?;
                Rule::Spread(self.side(first)?, m.line)
            }
            "moneyline" if yes_no && q.ends_with("end in a draw?") => Rule::Level,
            "moneyline" if yes_no => {
                Rule::Win(self.side(q.strip_prefix("Will ")?.split_once(" win ")?.0)?)
            }
            "moneyline" => Rule::Spread(self.side(first)?, 0.0),
            "halftime_result" if yes_no && q.ends_with("Draw at halftime?") => Rule::Level,
            "halftime_result" if yes_no => {
                Rule::Win(self.side(q.strip_suffix(" leading at halftime?")?)?)
            }
            "both_teams_to_score" if yes_no => Rule::BothScore,
            "exact_score" if yes_no => {
                let (_, score) = m.slug.split_once("-exact-score-")?;
                let (a, b) = score.split_once('-')?;
                Rule::Exact(a.parse().ok()?, b.parse().ok()?)
            }
            "exact_margin" if yes_no && q.ends_with(": Tie") => Rule::Level,
            "exact_margin" if yes_no => {
                let (head, range) = q.rsplit_once(" by ")?;
                let side = self.side(head.rsplit(": ").next()?)?;
                match range.strip_suffix('+') {
                    Some(from) => Rule::Margin(side, from.parse().ok()?, i32::MAX),
                    None => {
                        let (from, to) = range.split_once('-')?;
                        Rule::Margin(side, from.parse().ok()?, to.parse().ok()?)
                    }
                }
            }
            "first_to_score" if yes_no && q.ends_with(": Neither team to score first?") => {
                Rule::First(None)
            }
            "first_to_score" if yes_no => {
                Rule::First(Some(self.side(q.split_once(" to score first")?.0)?))
            }
            _ => return None,
        };
        let group = match (self.soccer, period) {
            _ if kind.ends_with("corners") => Group::Corners,
            (true, Period::Full | Period::Half(_)) => Group::Soccer,
            (false, _) if self.score_decides() => Group::Score(period),
            _ => return None,
        };
        Some(Bet {
            group,
            period,
            rule,
        })
    }

    fn score_decides(&self) -> bool {
        SCORE_LEAGUES.contains(&self.league.as_str()) || self.league.starts_with(BASKETBALL)
    }

    /// Markets of a whole best-of-n series. An even n can end level: left
    /// out. So are the winners of single maps: a forfeited map counts for the
    /// series, but its own market settles at a fair price. Of the reference
    /// bot's sets with a single map 12 of 72 broke, of all others 1 of 1,226.
    fn series(&self, n: usize, m: &Market) -> Option<Bet> {
        let first = m.outcomes[0].as_str();
        let q = m.question.as_str();
        let rule = match m.kind.as_str() {
            "moneyline" => Rule::Spread(self.side(first)?, 0.0),
            "map_handicap" => {
                q.contains(&format!(" ({:+}) vs ", m.line)).then_some(())?;
                Rule::Spread(self.side(first)?, m.line)
            }
            "totals" if first == "Over" && m.line < n as f64 => Rule::Over(None, m.line),
            _ => return None,
        };
        (n % 2 == 1).then_some(Bet {
            group: Group::Maps(n),
            period: Period::Full,
            rule,
        })
    }
}

/// How high one side has to be able to go so that every combination of the
/// rules can occur: the highest total, or a team total plus a lead.
fn reach<'a>(bets: impl Iterator<Item = &'a Bet>) -> i32 {
    let (mut total, mut side, mut lead) = (0.0f64, 0.0f64, 0.0f64);
    for b in bets {
        match b.rule {
            Rule::Over(None, l) => total = total.max(l.abs()),
            Rule::Over(Some(_), l) => side = side.max(l.abs()),
            Rule::Spread(_, l) => lead = lead.max(l.abs()),
            Rule::Exact(a, b) => side = side.max(f64::from(a.max(b))),
            Rule::Margin(_, from, to) => {
                lead = lead.max(f64::from(if to == i32::MAX { from } else { to }));
            }
            _ => {}
        }
    }
    total.max(side + lead).ceil() as i32 + 3
}

/// Every final result that matters for these bets.
fn finals(group: &Group, bets: &[&Bet], draw: bool) -> Vec<Final> {
    let top = reach(bets.iter().copied());
    let square = |end: i32| (0..=end).flat_map(move |a| (0..=end).map(move |b| [a, b]));
    let plain = |s: [i32; 2]| Final {
        halves: [s, [0, 0]],
        ..Final::default()
    };
    match group {
        Group::Score(period) => square(top)
            .filter(|s| draw || *period != Period::Full || s[0] != s[1])
            .map(plain)
            .collect(),
        Group::Corners | Group::Goals(_) => square(top).map(plain).collect(),
        Group::Statistic(_) => (0..=top).map(|n| plain([n, 0])).collect(),
        Group::Touchdowns(_) => (0..=top)
            .flat_map(|n| [None, Some(0)].map(|first| (n, first)))
            .filter(|(n, first)| *n > 0 || first.is_none())
            .map(|(n, first)| Final {
                first,
                ..plain([n, 0])
            })
            .collect(),
        Group::Maps(n) => {
            let wins = *n as i32 / 2 + 1;
            (0..wins)
                .flat_map(|k| [[wins, k], [k, wins]])
                .map(plain)
                .collect()
        }
        Group::Soccer => {
            let of = |p: Period| reach(bets.iter().copied().filter(|b| b.period == p));
            // Two halves together have to reach the full-time lines.
            let full = (of(Period::Full) + 1) / 2;
            let half = full.max(of(Period::Half(1))).max(of(Period::Half(2)));
            square(half.min(10))
                .flat_map(|h1| square(half.min(10)).map(move |h2| [h1, h2]))
                .flat_map(|halves| {
                    // The first goal falls in the first half that has one.
                    let half = halves.into_iter().find(|h| h[0] + h[1] > 0);
                    let scorers = [0, 1]
                        .into_iter()
                        .filter(move |i| half.is_some_and(|h| h[*i] > 0))
                        .map(Some);
                    scorers
                        .chain(half.is_none().then_some(None))
                        .map(move |first| Final { halves, first })
                })
                .collect()
        }
    }
}

/// All proven sets: pairs, and triples that contain no proven pair.
pub fn sets(bets: &[Bet], draw: bool) -> Vec<Legs> {
    let mut groups: BTreeMap<&Group, Vec<usize>> = BTreeMap::new();
    for (i, b) in bets.iter().enumerate() {
        groups.entry(&b.group).or_default().push(i);
    }
    let mut found = Vec::new();
    for (group, members) in groups {
        if members.len() > 1 {
            let own: Vec<&Bet> = members.iter().map(|i| &bets[*i]).collect();
            prove(&members, &own, &finals(group, &own, draw), &mut found);
        }
    }
    found
}

/// Bit sets over the distinguishable results, one per outcome.
struct Outcomes {
    legs: Vec<u16>,
    pays: Vec<Vec<u64>>,
    all: Vec<u64>,
}

impl Outcomes {
    fn new(members: &[usize], bets: &[&Bet], finals: &[Final]) -> Self {
        // Results in which every market pays the same are one and the same.
        let columns: HashSet<Vec<u8>> = finals
            .iter()
            .map(|f| bets.iter().map(|b| b.pays(f)).collect())
            .collect();
        let mut out = Self {
            legs: Vec::new(),
            pays: Vec::new(),
            all: vec![0; columns.len().div_ceil(64)],
        };
        for j in 0..columns.len() {
            out.all[j / 64] |= 1 << (j % 64);
        }
        for (k, member) in members.iter().enumerate() {
            for outcome in 0..2u16 {
                let full = if outcome == 0 { 2 } else { 0 };
                let mut bits = vec![0u64; out.all.len()];
                for (j, c) in columns.iter().enumerate() {
                    if c[k] == full {
                        bits[j / 64] |= 1 << (j % 64);
                    }
                }
                out.legs.push(2 * *member as u16 + outcome);
                out.pays.push(bits);
            }
        }
        out
    }

    /// Always or never paying means a line outside the modelled range.
    fn constant(&self, leg: usize) -> bool {
        let (a, b) = (&self.pays[leg], &self.pays[leg ^ 1]);
        [a, b].iter().any(|p| p.iter().all(|w| *w == 0))
    }
}

fn prove(members: &[usize], bets: &[&Bet], finals: &[Final], found: &mut Vec<Legs>) {
    let o = Outcomes::new(members, bets, finals);
    let usable: Vec<usize> = (0..o.legs.len()).filter(|l| !o.constant(*l)).collect();
    let n = o.legs.len();
    let mut paired = vec![false; n * n];
    let missing = |a: usize, b: usize| -> Vec<u64> {
        (0..o.all.len())
            .map(|w| o.all[w] & !(o.pays[a][w] | o.pays[b][w]))
            .collect()
    };
    for (i, &a) in usable.iter().enumerate() {
        for &b in usable[i + 1..].iter().filter(|b| **b / 2 != a / 2) {
            if missing(a, b).iter().all(|w| *w == 0) {
                paired[a * n + b] = true;
                found.push([o.legs[a], o.legs[b], NO_LEG]);
            }
        }
    }
    for (i, &a) in usable.iter().enumerate() {
        for (j, &b) in usable.iter().enumerate().skip(i + 1) {
            if b / 2 == a / 2 || paired[a * n + b] {
                continue;
            }
            let gap = missing(a, b);
            let Some(word) = gap.iter().position(|w| *w != 0) else {
                continue;
            };
            let bit = 1u64 << gap[word].trailing_zeros();
            for &c in &usable[j + 1..] {
                let fits = o.pays[c][word] & bit != 0
                    && c / 2 != a / 2
                    && c / 2 != b / 2
                    && !paired[a * n + c]
                    && !paired[b * n + c]
                    && gap.iter().zip(&o.pays[c]).all(|(g, p)| g & !p == 0);
                if fits {
                    found.push([o.legs[a], o.legs[b], o.legs[c]]);
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn sample(kind: &str, question: &str, line: f64, outcomes: [&str; 2]) -> Market {
    Market {
        condition: format!("0x{question}"),
        token: question.to_owned(),
        kind: kind.to_owned(),
        question: question.to_owned(),
        outcomes: outcomes.map(str::to_owned),
        line,
        slug: String::new(),
        group_title: String::new(),
        fee_rate: 0.05,
        start: 1_000,
        accepting: true,
        payout: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OU: [&str; 2] = ["Over", "Under"];
    const YN: [&str; 2] = ["Yes", "No"];

    fn context(key: &str, title: &str, markets: &[Market]) -> Context {
        Context::new(key, title, markets.iter()).unwrap()
    }

    /// Readable sets, e.g. "Over A: O/U 2.5 + Under A: O/U 3.5".
    fn named(c: &Context, markets: &[Market]) -> Vec<String> {
        let bets: Vec<Bet> = markets
            .iter()
            .map(|m| c.classify(m).unwrap_or_else(|| panic!("{m:?}")))
            .collect();
        sets(&bets, c.draw_possible())
            .iter()
            .map(|legs| {
                let name = |l: &u16| {
                    let m = &markets[*l as usize / 2];
                    format!("{} {}", m.outcomes[*l as usize % 2], m.question)
                };
                let used: Vec<String> = legs.iter().filter(|l| **l != NO_LEG).map(name).collect();
                used.join(" + ")
            })
            .collect()
    }

    fn soccer(markets: &[Market]) -> Vec<String> {
        let c = Context {
            soccer: true,
            ..context("epl-a-b-2027-01-01", "Leeds vs. Everton", markets)
        };
        named(&c, markets)
    }

    #[test]
    fn titles_name_both_sides() {
        assert_eq!(
            sides("Spurs vs. Wizards - Exact Margin"),
            Some(["Spurs", "Wizards"])
        );
        assert_eq!(
            sides("Hampton Pirates vs. North Carolina A&T Aggies (W)"),
            Some(["Hampton Pirates", "North Carolina A&T Aggies"])
        );
        assert_eq!(
            sides("Counter-Strike: BIG vs 1113 (BO3) - RES Showdown Europe"),
            Some(["BIG", "1113"])
        );
        assert_eq!(
            sides("Bodo - Glimt vs. Molde"),
            Some(["Bodo - Glimt", "Molde"])
        );
        assert_eq!(sides("Las Vegas Grand Prix: Driver Winner"), None);
    }

    #[test]
    fn lower_over_and_higher_under_always_pay() {
        let m = [
            sample("totals", "A: O/U 2.5", 2.5, OU),
            sample("totals", "A: O/U 3.5", 3.5, OU),
        ];
        assert_eq!(soccer(&m), ["Over A: O/U 2.5 + Under A: O/U 3.5"]);
    }

    #[test]
    fn three_way_result_is_a_triple() {
        let m = [
            sample("moneyline", "Will Leeds win on 2027-01-01?", 0.0, YN),
            sample(
                "moneyline",
                "Will Leeds vs. Everton end in a draw?",
                0.0,
                YN,
            ),
            sample("moneyline", "Will Everton win on 2027-01-01?", 0.0, YN),
        ];
        let found = soccer(&m);
        assert!(found.contains(
            &"Yes Will Leeds win on 2027-01-01? + Yes Will Leeds vs. Everton end in a draw? \
              + Yes Will Everton win on 2027-01-01?"
                .to_owned()
        ));
        // Two of the three cannot both happen, so two times No always pays.
        assert!(found.contains(
            &"No Will Leeds win on 2027-01-01? + No Will Everton win on 2027-01-01?".to_owned()
        ));
        assert_eq!(found.len(), 4);
    }

    #[test]
    fn halves_and_full_time_are_one_problem_in_soccer() {
        let mut exact = sample("soccer_exact_score", "Exact Score: 0 - 0?", 0.0, YN);
        exact.slug = "epl-lee-eve-2027-01-01-exact-score-0-0".into();
        let m = [
            sample(
                "soccer_first_half_team_totals",
                "Leeds vs. Everton: Leeds 1st Half O/U 0.5",
                0.5,
                OU,
            ),
            sample(
                "soccer_team_totals",
                "Leeds vs. Everton: Leeds O/U 0.5",
                0.5,
                OU,
            ),
            exact,
            sample(
                "soccer_first_to_score",
                "Leeds vs. Everton: Neither team to score first?",
                0.0,
                YN,
            ),
        ];
        let found = soccer(&m);
        // A goal in the first half is a goal in the match ...
        assert!(found.contains(
            &"Under Leeds vs. Everton: Leeds 1st Half O/U 0.5 + Over Leeds vs. Everton: Leeds O/U 0.5"
                .to_owned()
        ));
        // ... but not the other way round.
        assert!(!found.contains(
            &"Over Leeds vs. Everton: Leeds 1st Half O/U 0.5 + Under Leeds vs. Everton: Leeds O/U 0.5"
                .to_owned()
        ));
        // 0-0 and "nobody scores first" are the same event.
        assert!(found
            .iter()
            .any(|s| s.starts_with("Yes Exact Score") && s.contains("No Leeds vs. Everton: Nei")));
    }

    #[test]
    fn spread_and_winner_need_the_right_side() {
        let m = [
            sample(
                "spreads",
                "Spread: Spurs (-1.5)",
                -1.5,
                ["Spurs", "Wizards"],
            ),
            sample("moneyline", "Spurs vs. Wizards", 0.0, ["Spurs", "Wizards"]),
        ];
        let c = context("nba-sas-was-2027-01-01", "Spurs vs. Wizards", &m);
        assert_eq!(
            named(&c, &m),
            ["Wizards Spread: Spurs (-1.5) + Spurs Spurs vs. Wizards"]
        );
        // A handicap that does not match its text is not used.
        let wrong = sample("spreads", "Spread: Spurs (-1.5)", 1.5, ["Spurs", "Wizards"]);
        assert_eq!(c.classify(&wrong), None);
        let other = sample(
            "spreads",
            "Spread: Spurs (-1.5)",
            -1.5,
            ["Wizards", "Spurs"],
        );
        assert_eq!(c.classify(&other), None);
    }

    #[test]
    fn a_push_does_not_count_as_paying() {
        let teams = ["Saints", "Falcons"];
        let m = [
            sample("spreads", "Spread: Saints (-3)", -3.0, teams),
            sample("spreads", "Spread: Saints (-2.5)", -2.5, teams),
        ];
        let c = context("nfl-no-atl-2027-01-03", "Saints vs. Falcons", &m);
        // Saints by exactly 3: "-2.5" wins, "-3" pays half to both sides. So
        // "Saints -3" with "Falcons +2.5" leaves that result uncovered.
        assert_eq!(
            named(&c, &m),
            ["Falcons Spread: Saints (-3) + Saints Spread: Saints (-2.5)"]
        );
    }

    #[test]
    fn only_leagues_without_draws_rule_them_out() {
        let winner = |a: &'static str, b: &'static str| {
            [
                sample("moneyline", "winner", 0.0, [a, b]),
                sample("spreads", &format!("Spread: {a} (-0.5)"), -0.5, [a, b]),
            ]
        };
        // In the NFL a tie pays only half on the winner market, so "Falcons
        // win" with "Saints -0.5" is not a set.
        let m = winner("Saints", "Falcons");
        let c = context("nfl-no-atl-2027-01-03", "Saints vs. Falcons", &m);
        assert_eq!(
            named(&c, &m),
            ["Saints winner + Falcons Spread: Saints (-0.5)"]
        );
        let m = winner("Spurs", "Wizards");
        let c = context("nba-sas-was-2027-01-01", "Spurs vs. Wizards", &m);
        assert_eq!(named(&c, &m).len(), 2);
    }

    #[test]
    fn other_sports_are_left_out() {
        let m = [
            sample("moneyline", "x", 0.0, ["Sinner", "Alcaraz"]),
            sample("totals", "Sinner vs. Alcaraz: O/U 22.5", 22.5, OU),
        ];
        for key in [
            "atp-sin-alc-2027-01-10",
            "ufc-a-b-2027-01-10",
            "cricsm-a-b-2027-01-10",
        ] {
            let c = context(key, "Sinner vs. Alcaraz", &m);
            assert!(m.iter().all(|m| c.classify(m).is_none()), "{key}");
        }
    }

    #[test]
    fn player_thresholds_stay_with_the_player() {
        let m = [
            sample(
                "soccer_anytime_goalscorer",
                "Barry: Anytime Goalscorer",
                0.0,
                YN,
            ),
            sample("soccer_player_goals", "Barry: 2+ goals", 1.5, YN),
            sample("soccer_player_goals", "Calvert-Lewin: 3+ goals", 2.5, YN),
            sample(
                "soccer_player_goals_plus_assists",
                "Barry: 1+ goals + assists",
                0.5,
                YN,
            ),
        ];
        let mut found = soccer(&m);
        found.sort();
        assert_eq!(
            found,
            [
                "No Barry: 2+ goals + Yes Barry: 1+ goals + assists",
                "No Barry: Anytime Goalscorer + Yes Barry: 1+ goals + assists",
                "Yes Barry: Anytime Goalscorer + No Barry: 2+ goals",
            ]
        );
    }

    #[test]
    fn the_first_touchdown_is_a_touchdown() {
        let m = [
            sample("anytime_touchdowns", "Cam Ward: Anytime Touchdown", 0.0, YN),
            sample(
                "first_touchdowns",
                "Will Cam Ward score the first touchdown?",
                0.0,
                YN,
            ),
        ];
        let c = context("nfl-pit-ten-2027-01-03", "Steelers vs. Titans", &m);
        assert_eq!(
            named(&c, &m),
            ["Yes Cam Ward: Anytime Touchdown + No Will Cam Ward score the first touchdown?"]
        );
    }

    #[test]
    fn a_series_is_decided_by_maps_won() {
        let teams = ["BIG", "1113"];
        let handicap = "Map Handicap: BIG (-1.5) vs 1113 (+1.5)";
        let m = [
            sample("moneyline", "winner", 0.0, teams),
            sample("map_handicap", handicap, -1.5, teams),
            sample("totals", "Games Total: O/U 2.5", 2.5, OU),
        ];
        let title = "Counter-Strike: BIG vs 1113 (BO3) - RES Showdown";
        let c = context("cs2-big5-1113-2027-01-02", title, &m);
        assert_eq!(
            named(&c, &m),
            [
                "BIG winner + 1113 Map Handicap: BIG (-1.5) vs 1113 (+1.5)",
                // Without the 2-1 this needs the two 2-0 results as well.
                "1113 Map Handicap: BIG (-1.5) vs 1113 (+1.5) + Under Games Total: O/U 2.5",
                "1113 winner + BIG Map Handicap: BIG (-1.5) vs 1113 (+1.5) + Over Games Total: O/U 2.5",
            ]
        );
        // Single maps can be forfeited, a best of two can end level.
        let map = sample("child_moneyline", "x - Map 1 Winner", 0.0, teams);
        assert_eq!(c.classify(&map), None);
        let even = context("dota2-a-b-2027-01-02", "Dota 2: BIG vs 1113 (BO2)", &m);
        assert!(m.iter().all(|m| even.classify(m).is_none()));
    }

    #[test]
    fn real_wordings_are_understood() {
        let m = sample("totals", "x: O/U 217.5", 217.5, OU);
        let nba = context("nba-sas-was-2027-01-01", "Spurs vs. Wizards", &[m]);
        let bet = |c: &Context, kind: &str, q: &str, line: f64, o: [&str; 2]| {
            c.classify(&sample(kind, q, line, o))
                .map(|b| (b.group, b.rule))
        };
        let score = |p| Group::Score(p);
        assert_eq!(
            bet(
                &nba,
                "team_totals",
                "Wizards Team Total: O/U 102.5",
                102.5,
                OU
            ),
            Some((score(Period::Full), Rule::Over(Some(1), 102.5)))
        );
        assert_eq!(
            bet(
                &nba,
                "second_half_team_totals",
                "Wizards 2H Team Total: O/U 51.5",
                51.5,
                OU
            ),
            Some((score(Period::Half(2)), Rule::Over(Some(1), 51.5)))
        );
        assert_eq!(
            bet(
                &nba,
                "q1_spreads",
                "1Q Spread: Spurs (-4.5)",
                -4.5,
                ["Spurs", "Wizards"]
            ),
            Some((score(Period::Quarter(1)), Rule::Spread(0, -4.5)))
        );
        assert_eq!(
            bet(&nba, "exact_margin", "Exact Margin: Spurs by 1-5", 0.0, YN),
            Some((score(Period::Full), Rule::Margin(0, 1, 5)))
        );
        assert_eq!(
            bet(&nba, "exact_margin", "Exact Margin: Spurs by 25+", 0.0, YN),
            Some((score(Period::Full), Rule::Margin(0, 25, i32::MAX)))
        );
        let corner = sample("soccer_team_total_corners", "x", 2.5, OU);
        let epl = context(
            "epl-lee-eve-2027-01-01",
            "Leeds United FC vs. Everton FC",
            &[corner],
        );
        assert_eq!(
            bet(
                &epl,
                "soccer_team_total_corners",
                "Leeds United FC vs. Everton FC: Leeds United FC O/U 2.5 Corners",
                2.5,
                OU
            ),
            Some((Group::Corners, Rule::Over(Some(0), 2.5)))
        );
        assert_eq!(
            bet(
                &epl,
                "soccer_halftime_result",
                "Leeds United FC vs. Everton FC: Draw at halftime?",
                0.0,
                YN
            ),
            Some((Group::Soccer, Rule::Level))
        );
        assert_eq!(
            bet(
                &epl,
                "soccer_first_to_score",
                "Everton FC to score first vs. Leeds United FC?",
                0.0,
                YN
            ),
            Some((Group::Soccer, Rule::First(Some(1))))
        );
        // Quarters do not exist in soccer.
        assert_eq!(bet(&epl, "q1_totals", "x: O/U 1.5", 1.5, OU), None);
    }

    #[test]
    fn lines_outside_the_range_prove_nothing() {
        // "Under 9.5" of a best-of-three always pays; it must not turn every
        // other outcome into a set.
        let c = context("cs2-a-b-2027-01-02", "CS: BIG vs 1113 (BO3)", &[]);
        let m = [
            sample("totals", "Games Total: O/U 1.5", 1.5, OU),
            sample("moneyline", "x", 0.0, ["BIG", "1113"]),
        ];
        assert!(named(&c, &m).is_empty());
    }
}
