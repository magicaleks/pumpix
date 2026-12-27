//! Report of a backtest: the case is chosen on training trades and judged on holdout ones.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};

use crate::engine::event::{Event, Position, Reason, Reject};
use crate::engine::DAY_MS;

const MIN_DAYS: usize = 10;
const SAMPLES: usize = 10_000;
const COLUMNS: [&str; 12] = [
    "trades",
    "PnL",
    "no best",
    "no top 1%",
    "mean",
    "median",
    "winners",
    "days",
    "drawdown",
    "abandoned",
    "open",
    "halted",
];

#[derive(PartialEq, Debug)]
enum End {
    Exit(Reason),
    Abandoned,
    /// Still held at the end of its part, training or holdout.
    Open,
    /// Not a trade: only its cost counts.
    FailedBuy,
}

struct Entry {
    /// Unix ms, as `closed`. The two are equal for a failed buy and an open position.
    opened: f64,
    closed: f64,
    cost: u64,
    pnl: i64,
    end: End,
}

/// What one case of a backtest did.
#[derive(Default)]
pub struct Ledger {
    /// In the order of closing.
    entries: Vec<Entry>,
    rejects: Vec<(Reject, u64)>,
    /// UTC days since the epoch on which the daily loss limit refused a buy.
    halted: BTreeSet<u64>,
}

impl Ledger {
    /// Takes the events that `Engine::on` adds to its notes.
    pub fn add(&mut self, note: &Event) {
        let (position, pnl, end, closed) = match *note {
            Event::Opened(_) => return,
            Event::Rejected { reject, cost, time, .. } => {
                match self.rejects.iter_mut().find(|(known, _)| *known == reject) {
                    Some((_, count)) => *count += 1,
                    None => self.rejects.push((reject, 1)),
                }
                if reject == Reject::DailyLoss {
                    self.halted.insert((time / DAY_MS) as u64);
                }
                if cost > 0 {
                    let pnl = -(cost as i64);
                    self.entries.push(Entry { opened: time, closed: time, cost, pnl, end: End::FailedBuy });
                }
                return;
            }
            Event::Closed { position, pnl, reason, time } => (position, pnl, End::Exit(reason), time),
            Event::Abandoned { position, pnl, time } => (position, pnl, End::Abandoned, time),
            other => panic!("the engine does not note {other:?}"),
        };
        self.entries.push(Entry { opened: position.opened, closed, cost: position.cost, pnl, end });
    }

    /// Takes the positions held at the end of a part and what each would bring if sold now, so
    /// that a coin nobody trades any more does not hide a loss. They count on the day of opening.
    pub fn value(&mut self, open: impl Iterator<Item = (Position, i64)>) {
        self.entries.extend(open.map(|(Position { opened, cost, .. }, pnl)| Entry {
            opened,
            closed: opened,
            cost,
            pnl,
            end: End::Open,
        }));
        self.entries.sort_by(|a, b| a.closed.total_cmp(&b.closed));
    }
}

/// Amounts are in lamports.
struct Summary {
    trades: usize,
    pnl: i64,
    /// `None` without trades.
    quality: Option<Quality>,
    /// PnL by UTC day of closing, days since the epoch.
    days: BTreeMap<u64, i64>,
    drawdown: i64,
    abandoned: usize,
    open: usize,
    halted: usize,
}

struct Quality {
    without_best: i64,
    without_top: i64,
    /// Returns on cost.
    mean: f64,
    median: f64,
    winners: f64,
}

impl Summary {
    /// `entries` go in the order of closing.
    fn new<'a>(entries: impl Iterator<Item = &'a Entry>, halted: usize) -> Self {
        let (mut pnls, mut returns, mut days) = (Vec::new(), Vec::new(), BTreeMap::new());
        let (mut pnl, mut peak, mut drawdown, mut abandoned, mut open) = (0, 0, 0, 0, 0);
        for entry in entries {
            *days.entry((entry.closed / DAY_MS) as u64).or_default() += entry.pnl;
            pnl += entry.pnl;
            peak = peak.max(pnl);
            drawdown = drawdown.max(peak - pnl);
            if entry.end != End::FailedBuy {
                pnls.push(entry.pnl);
                returns.push(entry.pnl as f64 / entry.cost as f64);
                abandoned += usize::from(entry.end == End::Abandoned);
                open += usize::from(entry.end == End::Open);
            }
        }
        pnls.sort_unstable_by_key(|&pnl| Reverse(pnl));
        returns.sort_unstable_by(f64::total_cmp);
        let trades = pnls.len();
        // A loss is not luck: leaving it out would improve the result.
        let without = |best: usize| pnl - pnls[..best].iter().filter(|&&pnl| pnl > 0).sum::<i64>();
        let quality = (trades > 0).then(|| Quality {
            without_best: without(1),
            without_top: without(trades.div_ceil(100)),
            mean: returns.iter().sum::<f64>() / trades as f64,
            median: (returns[(trades - 1) / 2] + returns[trades / 2]) / 2.0,
            winners: pnls.iter().filter(|&&pnl| pnl > 0).count() as f64 / trades as f64,
        });
        Self { trades, pnl, quality, days, drawdown, abandoned, open, halted }
    }

    /// Values of `COLUMNS`.
    fn cells(&self) -> [String; COLUMNS.len()] {
        let percent = |share: f64| format!("{:.1}%", share * 100.0);
        let quality = self
            .quality
            .as_ref()
            .map(|q| [sol(q.without_best), sol(q.without_top), percent(q.mean), percent(q.median), percent(q.winners)]);
        let [without_best, without_top, mean, median, winners] = quality.unwrap_or_default();
        [
            self.trades.to_string(),
            sol(self.pnl),
            without_best,
            without_top,
            mean,
            median,
            winners,
            format!("{}/{}", self.days.values().filter(|&&pnl| pnl > 0).count(), self.days.len()),
            sol(self.drawdown),
            self.abandoned.to_string(),
            self.open.to_string(),
            self.halted.to_string(),
        ]
    }
}

/// `split` is Unix ms. `cases` are labels, one per ledger, in the same order.
pub fn print(cases: &[String], ledgers: &[Ledger], split: f64, out: &mut impl Write) -> io::Result<()> {
    let split_day = (split / DAY_MS) as u64;
    let mut ranking: Vec<_> = cases
        .iter()
        .zip(ledgers)
        .map(|(case, ledger)| {
            let entries = ledger.entries.iter().filter(|e| e.opened < split && e.closed < split);
            (case, ledger, Summary::new(entries, ledger.halted.range(..split_day).count()))
        })
        .collect();
    ranking.sort_by_key(|(_, _, training)| Reverse(training.quality.as_ref().map(|q| q.without_best)));

    let day = date(split_day);
    writeln!(out, "Training: trades opened before {day} UTC, cases sorted by PnL without the best trade")?;
    writeln!(out, "Amounts are in SOL, mean and median are returns on cost.")?;
    writeln!(out, "Failed buys are not trades, but their costs are in PnL, drawdown and days.")?;
    writeln!(out, "Days are profitable/active, an active day has a trade or a failed buy.")?;
    writeln!(out, "Positions open at the end of a part are sold at the last price, on the day of opening.")?;
    writeln!(out, "Halted counts days cut short by the daily loss limit: such results do not compare.\n")?;
    let mut rows = vec![["case"].iter().chain(&COLUMNS).map(|c| c.to_string()).collect()];
    for (case, _, training) in &ranking {
        let mut row = vec![case.to_string()];
        row.extend(training.cells());
        rows.push(row);
    }
    table(&rows, out)?;

    let Some((case, ledger, training)) = ranking.first().filter(|(_, _, training)| training.trades > 0) else {
        return writeln!(out, "No case has training trades, so none is chosen.");
    };
    let entries = || ledger.entries.iter().filter(|e| e.opened >= split);
    let holdout = Summary::new(entries(), ledger.halted.range(split_day..).count());
    writeln!(out, "Chosen case: {case}")?;
    writeln!(out, "Cases tried: {}. The more were tried, the more of the training result is luck.", cases.len())?;
    writeln!(out, "Holdout: trades opened from {day} UTC on. Holdout results of the other cases are not printed.\n")?;
    let mut rows = vec![["", "training", "holdout"].map(String::from).to_vec()];
    let columns = COLUMNS.iter().zip(training.cells()).zip(holdout.cells());
    rows.extend(columns.map(|((column, training), holdout)| vec![column.to_string(), training, holdout]));
    table(&rows, out)?;

    let mut rows = vec![["holdout day", "PnL"].map(String::from).to_vec()];
    rows.extend(holdout.days.iter().map(|(&day, &pnl)| vec![date(day), sol(pnl)]));
    table(&rows, out)?;

    let count = holdout.days.len();
    match interval(&holdout.days.into_values().collect::<Vec<_>>()) {
        Some((low, high)) => {
            let (mean, low, high) = (sol(holdout.pnl / count as i64), sol(low), sol(high));
            writeln!(out, "Mean PnL of an active holdout day: {mean} SOL")?;
            writeln!(out, "95% interval of the mean: {low} to {high} SOL, bootstrap over {count} days\n")?;
        }
        None => {
            writeln!(out, "Too few holdout days for an interval of the mean daily PnL: {count}, needed {MIN_DAYS}\n")?;
        }
    }

    let mut ends = BTreeMap::<String, (usize, i64)>::new();
    for entry in entries() {
        let end = if let End::Exit(reason) = entry.end { format!("{reason:?}") } else { format!("{:?}", entry.end) };
        let (count, pnl) = ends.entry(end).or_default();
        *count += 1;
        *pnl += entry.pnl;
    }
    let mut rows = vec![["holdout exit", "count", "PnL"].map(String::from).to_vec()];
    rows.extend(ends.into_iter().map(|(end, (count, pnl))| vec![end, count.to_string(), sol(pnl)]));
    table(&rows, out)?;

    let mut rejects: Vec<_> = ledger.rejects.iter().collect();
    rejects.sort_by_key(|(_, count)| Reverse(*count));
    let mut rows = vec![["reject, whole run", "count"].map(String::from).to_vec()];
    rows.extend(rejects.iter().map(|(reject, count)| vec![format!("{reject:?}"), count.to_string()]));
    table(&rows, out)
}

fn sol(lamports: i64) -> String {
    format!("{:.4}", lamports as f64 / 1e9)
}

/// The first row is the header, the first column is aligned to the left.
fn table(rows: &[Vec<String>], out: &mut impl Write) -> io::Result<()> {
    let width = |column: usize| rows.iter().map(|row| row[column].chars().count()).fold(0, usize::max);
    let widths: Vec<usize> = (0..rows[0].len()).map(width).collect();
    for row in rows {
        let mut line = format!("{:<1$}", row[0], widths[0]);
        for (cell, width) in row.iter().zip(&widths).skip(1) {
            line += &format!("  {cell:>width$}");
        }
        writeln!(out, "{}", line.trim_end())?;
    }
    writeln!(out)
}

/// 95% interval of the mean, by bootstrap. `None` for fewer than `MIN_DAYS` days.
fn interval(days: &[i64]) -> Option<(i64, i64)> {
    let count = days.len();
    if count < MIN_DAYS {
        return None;
    }
    // SplitMix64.
    let mut state = 0u64;
    let mut random = || {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let z = (state ^ (state >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        let z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };
    let mut mean = || (0..count).map(|_| days[(random() % count as u64) as usize]).sum::<i64>() / count as i64;
    let mut means: Vec<i64> = (0..SAMPLES).map(|_| mean()).collect();
    means.sort_unstable();
    let tail = SAMPLES / 40;
    Some((means[tail], means[SAMPLES - 1 - tail]))
}

/// 00:00 UTC of a `YYYY-MM-DD` date, Unix ms.
pub fn parse_day(text: &str) -> Option<f64> {
    let mut parts = text.split('-').map(|part| part.parse::<u32>().ok().map(u64::from));
    let (year, month, day) = (parts.next()??, parts.next()??, parts.next()??);
    // Years are counted from March, so that a leap day ends its year.
    let year = year.checked_sub(u64::from(month < 3))?;
    let days = 365 * year + year / 4 - year / 100 + year / 400 + (153 * ((month + 9) % 12) + 2) / 5 + day;
    let day = days.checked_sub(719_469)?;
    (date(day) == text).then_some(day as f64 * DAY_MS)
}

/// `YYYY-MM-DD` of a day since the epoch.
fn date(day: u64) -> String {
    let day = day + 719_468;
    let (era, day) = (day / 146_097, day % 146_097);
    let year = (day - day / 1460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    // Counted from March, as in `parse_day`.
    let month = (5 * day + 2) / 153;
    let year = era * 400 + year + u64::from(month > 9);
    format!("{year:04}-{:02}-{:02}", (month + 2) % 12 + 1, day - (153 * month + 2) / 5 + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::strategy::Exit;
    use crate::key::Key;

    const SPLIT: f64 = 20.0 * DAY_MS;
    const MINT: Key = Key([1; 32]);

    /// A trade by days of opening and closing and PnL in SOL. It costs 10 SOL.
    fn closed(opened: f64, closed: f64, pnl: i64) -> Event {
        let position = Position {
            mint: MINT,
            tokens: 1,
            cost: 10_000_000_000,
            price: 1.0,
            peak: 1.0,
            exit: Exit::default(),
            opened: opened * DAY_MS,
        };
        Event::Closed { position, pnl: pnl * 1_000_000_000, reason: Reason::Take, time: closed * DAY_MS }
    }

    fn ledger(trades: &[(f64, f64, i64)]) -> Ledger {
        let mut ledger = Ledger::default();
        trades.iter().for_each(|&(opened, end, pnl)| ledger.add(&closed(opened, end, pnl)));
        ledger
    }

    fn rejected(cost: u64, day: f64) -> Event {
        Event::Rejected { mint: MINT, reject: Reject::Slippage, cost, time: day * DAY_MS }
    }

    fn report(cases: &[&str], ledgers: &[Ledger]) -> String {
        let mut out = Vec::new();
        print(&cases.iter().map(|c| c.to_string()).collect::<Vec<_>>(), ledgers, SPLIT, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    /// Cells of the first line that starts with `name`.
    fn line<'a>(report: &'a str, name: &str) -> Vec<&'a str> {
        report.lines().map(|l| l.split_whitespace().collect::<Vec<_>>()).find(|l| l.first() == Some(&name)).unwrap()
    }

    #[test]
    fn a_trade_across_the_split_counts_in_training_as_valued_there() {
        let mut ledger = ledger(&[(18.0, 19.9, 1)]);
        let Event::Closed { position, .. } = closed(19.0, 0.0, 0) else { unreachable!() };
        ledger.value([(position, -2_000_000_000)].into_iter());
        ledger.add(&closed(19.0, 20.0, 9));
        ledger.add(&closed(20.0, 20.5, 4));
        let report = report(&["a"], &[ledger]);
        assert_eq!(line(&report, "trades"), ["trades", "2", "1"]);
        assert_eq!(line(&report, "PnL"), ["PnL", "-1.0000", "4.0000"]);
        assert_eq!(line(&report, "open"), ["open", "1", "0"]);
        assert_eq!(line(&report, "1970-01-21"), ["1970-01-21", "4.0000"]);
    }

    #[test]
    fn a_failed_buy_costs_in_its_part_but_is_not_a_trade() {
        let mut ledger = ledger(&[(1.0, 2.0, 1), (20.0, 20.5, 4)]);
        for note in [rejected(500_000_000, 3.0), rejected(250_000_000, 21.0), rejected(0, 21.0)] {
            ledger.add(&note);
        }
        let report = report(&["a"], &[ledger]);
        assert_eq!(line(&report, "trades"), ["trades", "1", "1"]);
        assert_eq!(line(&report, "PnL"), ["PnL", "0.5000", "3.7500"]);
        assert_eq!(line(&report, "mean"), ["mean", "10.0%", "40.0%"]);
        assert_eq!(line(&report, "winners"), ["winners", "100.0%", "100.0%"]);
        assert_eq!(line(&report, "days"), ["days", "1/2", "1/2"]);
        assert_eq!(line(&report, "drawdown"), ["drawdown", "0.5000", "0.2500"]);
        assert_eq!(line(&report, "FailedBuy"), ["FailedBuy", "1", "-0.2500"]);
        assert_eq!(line(&report, "Slippage"), ["Slippage", "3"]);
    }

    #[test]
    fn one_lucky_trade_does_not_win_and_a_tie_goes_to_the_first_case() {
        let lucky = ledger(&[(1.0, 2.0, 9), (2.0, 3.0, -1), (3.0, 4.0, -1)]);
        let steady = || ledger(&[(1.0, 2.0, 1), (2.0, 3.0, 1)]);
        let loser = ledger(&[(1.0, 2.0, -5)]);
        let ledgers = [ledger(&[]), lucky, loser, steady(), steady()];
        let report = report(&["idle", "lucky", "loser", "steady", "same"], &ledgers);
        assert_eq!(line(&report, "loser")[3], "-5.0000");
        assert!(report.contains("Chosen case: steady\n"), "{report}");
    }

    #[test]
    fn a_summary_of_five_trades() {
        let trades = [(1.0, 1.0, 3), (1.0, 1.0, -1), (2.0, 2.0, 2), (2.0, 2.0, -4), (3.0, 3.0, 1)];
        assert_eq!(
            Summary::new(ledger(&trades).entries.iter(), 0).cells(),
            ["5", "1.0000", "-2.0000", "-2.0000", "2.0%", "10.0%", "60.0%", "2/3", "4.0000", "0", "0", "0"]
        );
        let loss_first = ledger(&[(1.0, 1.0, -2), (1.0, 1.0, 1)]);
        assert_eq!(Summary::new(loss_first.entries.iter(), 0).drawdown, 2_000_000_000);
    }

    #[test]
    fn a_position_nobody_buys_back_counts_against_its_case() {
        let mut stuck = ledger(&[(1.0, 2.0, 1), (2.0, 3.0, 1)]);
        let Event::Closed { position, .. } = closed(4.0, 0.0, 0) else { unreachable!() };
        stuck.value([(position, -9_000_000_000)].into_iter());
        let report = report(&["stuck", "modest"], &[stuck, ledger(&[(1.0, 2.0, 1), (2.0, 3.0, 0)])]);
        assert_eq!(line(&report, "stuck")[1..4], ["3", "-7.0000", "-8.0000"]);
        assert!(report.contains("Chosen case: modest\n"), "{report}");
    }

    #[test]
    fn days_stopped_by_the_loss_limit_are_counted_once_each_in_their_part() {
        let mut ledger = ledger(&[(1.0, 2.0, 1)]);
        for day in [3.0, 3.5, 19.9, 20.0] {
            ledger.add(&Event::Rejected { mint: MINT, reject: Reject::DailyLoss, cost: 0, time: day * DAY_MS });
        }
        ledger.add(&rejected(1, 5.0));
        let report = report(&["a"], &[ledger]);
        assert_eq!(line(&report, "halted"), ["halted", "2", "1"]);
    }

    #[test]
    fn an_interval_needs_ten_days() {
        assert_eq!(interval(&[5; 9]), None);
        assert_eq!(interval(&[5; 10]), Some((5, 5)));
    }

    #[test]
    fn days_convert_both_ways_and_invalid_ones_do_not() {
        assert_eq!(parse_day("1970-01-01"), Some(0.0));
        assert_eq!(parse_day("2024-02-29"), Some(1_709_164_800_000.0));
        for text in ["2023-02-29", "2024-13-01", "2024-04-31", "2024-01-00", "2024-1-1", "2024-01-01-01", "today"] {
            assert_eq!(parse_day(text), None, "{text}");
        }
    }

    #[test]
    fn missing_trades_leave_empty_cells() {
        let nothing = report(&["a"], &[Ledger::default()]);
        assert_eq!(line(&nothing, "a"), ["a", "0", "0.0000", "0/0", "0.0000", "0", "0", "0"]);
        assert!(nothing.contains("No case has training trades"));

        let no_holdout = report(&["a"], &[ledger(&[(1.0, 2.0, 1)])]);
        assert_eq!(line(&no_holdout, "trades"), ["trades", "1", "0"]);
        assert_eq!(line(&no_holdout, "mean"), ["mean", "10.0%"]);
        assert!(no_holdout.contains("Too few holdout days"));
    }
}
