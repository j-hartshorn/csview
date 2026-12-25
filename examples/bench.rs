use std::collections::BTreeMap;
use std::fs::{self, File};
use std::hint::black_box;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use csview::app::{App, Pos};
use csview::format::{CSV, Format, split_ending};
use csview::query::Query;
use csview::search::{self, Progress, Search};
use csview::source::Source;
use csview::table::Table;
use csview::ui::View;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{Event, KeyCode, KeyEvent};

const FIXTURE_DIR: &str = "/tmp/csview-bench";

#[derive(Clone, Debug)]
struct BenchEntry {
    median_us: f64,
    p95_us: f64,
    bytes: usize,
}

struct Config {
    filter: Option<String>,
    save_baseline: Option<PathBuf>,
    compare: Option<PathBuf>,
    quick: bool,
    regen: bool,
}

impl Config {
    fn parse() -> Result<Self> {
        let mut args = std::env::args().skip(1);
        let mut cfg = Self {
            filter: None,
            save_baseline: None,
            compare: None,
            quick: false,
            regen: false,
        };
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--filter" => {
                    cfg.filter = Some(args.next().context("--filter requires a value")?);
                }
                "--save-baseline" => {
                    cfg.save_baseline = Some(PathBuf::from(
                        args.next().context("--save-baseline requires a path")?,
                    ));
                }
                "--compare" => {
                    cfg.compare = Some(PathBuf::from(
                        args.next().context("--compare requires a path")?,
                    ));
                }
                "--quick" => cfg.quick = true,
                "--regen" => cfg.regen = true,
                "-h" | "--help" => {
                    println!(
                        "Usage: cargo run --release --example bench -- [OPTIONS]\n\
                         \n\
                         Options:\n\
                         \x20 --filter <substr>        Run only benchmarks whose name contains <substr>\n\
                         \x20 --save-baseline <path>   Write JSON results to <path>\n\
                         \x20 --compare <path>         Compare against saved JSON baseline at <path>\n\
                         \x20 --quick                  Fewer iterations for rapid checks\n\
                         \x20 --regen                  Regenerate synthetic CSV fixtures in /tmp/csview-bench"
                    );
                    std::process::exit(0);
                }
                other => bail!("unknown argument: {other}"),
            }
        }
        Ok(cfg)
    }

    fn matches(&self, name: &str) -> bool {
        self.filter.as_deref().is_none_or(|f| name.contains(f))
    }

    fn iters(&self, normal: usize) -> usize {
        if self.quick {
            (normal / 3).max(2)
        } else {
            normal
        }
    }
}

struct Fixtures {
    simple: PathBuf,
    quoted: PathBuf,
    wide: PathBuf,
    unicode: PathBuf,
}

impl Fixtures {
    fn ensure(regen: bool) -> Result<Self> {
        let dir = Path::new(FIXTURE_DIR);
        fs::create_dir_all(dir)?;
        let simple = dir.join("simple_100mb.csv");
        let quoted = dir.join("quoted_60mb.csv");
        let wide = dir.join("wide_60mb.csv");
        let unicode = dir.join("unicode_20mb.csv");

        if regen || !simple.exists() {
            gen_simple(&simple)?;
        }
        if regen || !quoted.exists() {
            gen_quoted(&quoted)?;
        }
        if regen || !wide.exists() {
            gen_wide(&wide)?;
        }
        if regen || !unicode.exists() {
            gen_unicode(&unicode)?;
        }

        // Warm OS page cache so timings are reproducible.
        for p in [&simple, &quoted, &wide, &unicode] {
            let data = fs::read(p)?;
            black_box(data.len());
        }

        Ok(Self {
            simple,
            quoted,
            wide,
            unicode,
        })
    }
}

fn gen_simple(path: &Path) -> Result<()> {
    let mut w = BufWriter::with_capacity(4 << 20, File::create(path)?);
    w.write_all(
        b"id,user_id,city,category,status,amount,tax,score,created_at,updated_at,region,tag\n",
    )?;
    let cities = [
        "London", "Tokyo", "NewYork", "Berlin", "Sydney", "Toronto", "Paris", "Seoul",
    ];
    let cats = [
        "books",
        "electronics",
        "clothing",
        "grocery",
        "travel",
        "music",
        "home",
        "sports",
    ];
    let statuses = ["active", "pending", "closed", "paused"];
    let regions = ["eu-west", "ap-east", "us-east", "us-west"];
    let n_rows = 1_100_000usize;
    for i in 0..n_rows {
        let day = (i % 28) + 1;
        let amt_int = (i % 10000) / 100;
        let amt_frac = i % 100;
        let tax_int = (i % 500) / 100;
        let tax_frac = (i % 500) % 100;
        if i == n_rows - 10 {
            writeln!(
                w,
                "{i},usr_{:05},{},{},{},{amt_int}.{amt_frac:02},{tax_int}.{tax_frac:02},{},2026-01-{day:02}T12:00:00Z,2026-06-{day:02}T15:30:00Z,{},NEEDLE_LAST_ROW_TAG",
                i % 50000,
                cities[i & 7],
                cats[(i >> 3) & 7],
                statuses[i & 3],
                i % 100,
                regions[(i >> 5) & 3],
            )?;
        } else {
            writeln!(
                w,
                "{i},usr_{:05},{},{},{},{amt_int}.{amt_frac:02},{tax_int}.{tax_frac:02},{},2026-01-{day:02}T12:00:00Z,2026-06-{day:02}T15:30:00Z,{},tag_{:03}",
                i % 50000,
                cities[i & 7],
                cats[(i >> 3) & 7],
                statuses[i & 3],
                i % 100,
                regions[(i >> 5) & 3],
                i % 997,
            )?;
        }
    }
    w.flush()?;
    Ok(())
}

fn gen_quoted(path: &Path) -> Result<()> {
    let mut w = BufWriter::with_capacity(4 << 20, File::create(path)?);
    w.write_all(b"id,title,notes,address,author,tags,price,rating,date,extra\n")?;
    let n_rows = 300_000usize;
    for i in 0..n_rows {
        let day = (i % 28) + 1;
        let p_int = (i % 9999) / 100;
        let p_frac = (i % 9999) % 100;
        let rating = (i % 5) + 1;
        let extra = if i == n_rows - 10 {
            "NEEDLE_QUOTED_END"
        } else {
            ""
        };
        if i % 3 == 0 {
            write!(
                w,
                "{i},\"Item \"\"#{i}\"\", deluxe\",\"Line 1 for {i}, with \"\"quoted\"\" text\nLine 2 continuation, still inside field\",\"{} Main St, Apt {}, Suite B\",\"Author, Name {}\",\"alpha,beta,gamma\",{p_int}.{p_frac:02},{rating},2026-05-{day:02},\"",
                100 + (i % 900),
                i % 50,
                i % 200,
            )?;
        } else {
            write!(
                w,
                "{i},\"Item \"\"#{i}\"\", deluxe\",\"Plain quoted note {i}, comma inside, \"\"ok\"\"\",\"{} Main St, Apt {}, Suite B\",\"Author, Name {}\",\"alpha,beta,gamma\",{p_int}.{p_frac:02},{rating},2026-05-{day:02},\"",
                100 + (i % 900),
                i % 50,
                i % 200,
            )?;
        }
        if extra.is_empty() {
            writeln!(w, "ref-{}\"", i % 1000)?;
        } else {
            writeln!(w, "{extra}\"")?;
        }
    }
    w.flush()?;
    Ok(())
}

fn gen_wide(path: &Path) -> Result<()> {
    let mut w = BufWriter::with_capacity(4 << 20, File::create(path)?);
    let ncols = 200usize;
    for c in 0..ncols {
        if c > 0 {
            w.write_all(b",")?;
        }
        write!(w, "col_{c:03}")?;
    }
    w.write_all(b"\n")?;
    let tails: Vec<String> = (0..16)
        .map(|k| {
            (1..ncols - 1)
                .map(|c| format!("v{k}_{c:03}"))
                .collect::<Vec<_>>()
                .join(",")
        })
        .collect();
    let n_rows = 35_000usize;
    for i in 0..n_rows {
        if i == n_rows - 5 {
            writeln!(w, "{i},{},NEEDLE_WIDE_END", tails[i & 15])?;
        } else {
            writeln!(w, "{i},{},end_{}", tails[i & 15], i % 100)?;
        }
    }
    w.flush()?;
    Ok(())
}

fn gen_unicode(path: &Path) -> Result<()> {
    let mut w = BufWriter::with_capacity(4 << 20, File::create(path)?);
    w.write_all(b"id,jp_title,accent_name,description,emoji_status,long_cell,tabbed,code\n")?;
    let titles = [
        "東京データ分析レポート",
        "日本語の長いセル幅テスト文字列",
        "大阪・京都サマリー",
        "横浜プロジェクト計画書",
    ];
    let names = ["José García", "François Müller", "Zoë Björk", "Łukasz Żółć"];
    let emojis = ["✅ 完了", "🚧 進行中", "⚠️ 確認待ち", "🔥 優先"];
    let n_rows = 90_000usize;
    for i in 0..n_rows {
        writeln!(
            w,
            "{i},{},{},\"説明 {i}: café naïve\n2行目データ\",{},\"長い文字列テスト_{i}_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\"colA\tcolB\t{i}\",CODE_{:06}",
            titles[i & 3],
            names[(i >> 2) & 3],
            emojis[(i >> 4) & 3],
            i,
        )?;
    }
    w.flush()?;
    Ok(())
}

fn measure<F: FnMut()>(
    name: &str,
    warmup: usize,
    iters: usize,
    bytes: usize,
    mut f: F,
    results: &mut BTreeMap<String, BenchEntry>,
    baseline: &BTreeMap<String, BenchEntry>,
) {
    for _ in 0..warmup {
        f();
    }
    let mut samples = Vec::with_capacity(iters);
    for _ in 0..iters {
        let t0 = Instant::now();
        f();
        samples.push(t0.elapsed());
    }
    samples.sort_unstable();
    let median_us = percentile(&samples, 0.50);
    let p95_us = percentile(&samples, 0.95);
    let entry = BenchEntry {
        median_us,
        p95_us,
        bytes,
    };
    print_row(name, &entry, baseline.get(name));
    results.insert(name.to_string(), entry);
}

fn percentile(sorted: &[Duration], p: f64) -> f64 {
    let idx = ((sorted.len().saturating_sub(1)) as f64 * p).round() as usize;
    sorted[idx].as_secs_f64() * 1e6
}

fn fmt_time(us: f64) -> String {
    if us >= 1_000_000.0 {
        format!("{:>7.2} s ", us / 1e6)
    } else if us >= 1_000.0 {
        format!("{:>7.2} ms", us / 1e3)
    } else {
        format!("{:>7.1} us", us)
    }
}

fn print_row(name: &str, cur: &BenchEntry, base: Option<&BenchEntry>) {
    let tput = if cur.bytes > 0 && cur.median_us > 0.0 {
        let mbs = (cur.bytes as f64 / 1e6) / (cur.median_us / 1e6);
        format!("{mbs:>8.1} MB/s")
    } else {
        format!("{:>13}", "-")
    };
    let cmp = match base {
        Some(b) if cur.median_us > 0.0 => {
            let ratio = b.median_us / cur.median_us;
            let base_str = fmt_time(b.median_us);
            format!("  base={base_str}  {ratio:>6.2}x")
        }
        _ => String::new(),
    };
    println!(
        "{name:<42}  med={}  p95={}  {tput}{cmp}",
        fmt_time(cur.median_us),
        fmt_time(cur.p95_us),
    );
}

fn open_indexed(path: &Path) -> Result<Source> {
    let src = Source::open(path, None, Some(b'"'))?;
    src.wait_until_indexed();
    Ok(src)
}

fn run_search_to_completion(
    table: &Table,
    pattern: &str,
    forward: bool,
    start: Pos,
) -> Result<Option<Pos>> {
    // Intentionally omit explicit type on `pat` so `search::compile` can switch return types cleanly.
    let pat = search::compile(pattern)?;
    let mut search = Search::new(pat, forward, start);
    loop {
        match search.advance(table) {
            Progress::Pending => {}
            Progress::Found { at, .. } => return Ok(Some(at)),
            Progress::NotFound => return Ok(None),
        }
    }
}

fn run_source_suite(
    cfg: &Config,
    fx: &Fixtures,
    res: &mut BTreeMap<String, BenchEntry>,
    base: &BTreeMap<String, BenchEntry>,
) -> Result<()> {
    let simple_bytes = fs::metadata(&fx.simple)?.len() as usize;
    let quoted_bytes = fs::metadata(&fx.quoted)?.len() as usize;
    let wide_bytes = fs::metadata(&fx.wide)?.len() as usize;

    // Pure open + first-row latency without waiting for background indexing inside the timed region.
    let name = "source/open_first_row/simple_100mb";
    if cfg.matches(name) {
        let mut samples = Vec::new();
        for trial in 0..(1 + cfg.iters(15)) {
            let t0 = Instant::now();
            let s = Source::open(&fx.simple, None, Some(b'"'))?;
            black_box(s.row(0).len());
            let dt = t0.elapsed();
            s.wait_until_indexed();
            if trial > 0 {
                samples.push(dt);
            }
        }
        samples.sort_unstable();
        let entry = BenchEntry {
            median_us: percentile(&samples, 0.50),
            p95_us: percentile(&samples, 0.95),
            bytes: 0,
        };
        print_row(name, &entry, base.get(name));
        res.insert(name.to_string(), entry);
    }

    for (label, path, bytes) in [
        ("source/index/simple_100mb", &fx.simple, simple_bytes),
        ("source/index/quoted_60mb", &fx.quoted, quoted_bytes),
        ("source/index/wide_60mb", &fx.wide, wide_bytes),
    ] {
        if cfg.matches(label) {
            measure(
                label,
                1,
                cfg.iters(7),
                bytes,
                || {
                    let s = Source::open(path, None, Some(b'"')).unwrap();
                    s.wait_until_indexed();
                    black_box(s.rows());
                },
                res,
                base,
            );
        }
    }

    let need_seek = cfg.matches("source/random_row_seek/simple_100mb")
        || cfg.matches("source/rows_from_40/simple_100mb");
    if need_seek {
        let src = open_indexed(&fx.simple)?;
        let total = src.rows();

        let name = "source/random_row_seek/simple_100mb";
        if cfg.matches(name) {
            // 1,000 seeks hitting stride boundaries (255, 256, 511, etc.)
            let targets: Vec<usize> = (0..1000)
                .map(|i| ((i * 7919) % (total - 260)) + (i % 256))
                .collect();
            measure(
                name,
                2,
                cfg.iters(15),
                0,
                || {
                    let mut acc = 0usize;
                    for &r in &targets {
                        acc += src.row(r).len();
                    }
                    black_box(acc);
                },
                res,
                base,
            );
        }

        let name = "source/rows_from_40/simple_100mb";
        if cfg.matches(name) {
            let starts: Vec<usize> = (0..200).map(|i| (i * 5000 + 250) % (total - 50)).collect();
            measure(
                name,
                2,
                cfg.iters(25),
                0,
                || {
                    let mut acc = 0usize;
                    for &r in &starts {
                        for row in src.rows_from(r).take(40) {
                            acc += row.len();
                        }
                    }
                    black_box(acc);
                },
                res,
                base,
            );
        }
    }

    Ok(())
}

fn run_format_suite(
    cfg: &Config,
    fx: &Fixtures,
    res: &mut BTreeMap<String, BenchEntry>,
    base: &BTreeMap<String, BenchEntry>,
) -> Result<()> {
    let any_format = [
        "format/sniff_delimiter",
        "format/row_end_scan",
        "format/fields_scan",
        "format/decode",
        "format/encode",
    ]
    .iter()
    .any(|prefix| {
        cfg.matches(prefix) || cfg.filter.as_deref().is_some_and(|f| f.contains("format"))
    });
    if !any_format {
        return Ok(());
    }

    let simple_data = fs::read(&fx.simple)?;
    let quoted_data = fs::read(&fx.quoted)?;
    let wide_data = fs::read(&fx.wide)?;

    let name = "format/sniff_delimiter/simple_100mb";
    if cfg.matches(name) {
        measure(
            name,
            5,
            cfg.iters(50),
            0,
            || {
                let mut acc = 0usize;
                for _ in 0..50 {
                    acc += Format::sniff_delimiter(&simple_data, Some(b'"')) as usize;
                }
                black_box(acc);
            },
            res,
            base,
        );
    }

    let name = "format/sniff_delimiter/quoted_60mb";
    if cfg.matches(name) {
        measure(
            name,
            5,
            cfg.iters(50),
            0,
            || {
                let mut acc = 0usize;
                for _ in 0..50 {
                    acc += Format::sniff_delimiter(&quoted_data, Some(b'"')) as usize;
                }
                black_box(acc);
            },
            res,
            base,
        );
    }

    for (label, data) in [
        ("format/row_end_scan/simple_100mb", &simple_data),
        ("format/row_end_scan/quoted_60mb", &quoted_data),
    ] {
        if cfg.matches(label) {
            measure(
                label,
                1,
                cfg.iters(7),
                data.len(),
                || {
                    let mut pos = 0;
                    let mut rows = 0usize;
                    while pos < data.len() {
                        pos = CSV.row_end(data, pos);
                        rows += 1;
                    }
                    black_box(rows);
                },
                res,
                base,
            );
        }
    }

    for (label, data, max_rows) in [
        ("format/fields_scan/simple_200k", &simple_data, 200_000usize),
        ("format/fields_scan/quoted_60mb", &quoted_data, usize::MAX),
        ("format/fields_scan/wide_60mb", &wide_data, usize::MAX),
    ] {
        if cfg.matches(label) {
            // Precompute exact byte length covered for accurate MB/s.
            let mut pos = 0;
            let mut r = 0;
            while pos < data.len() && r < max_rows {
                pos = CSV.row_end(data, pos);
                r += 1;
            }
            let slice = &data[..pos];
            measure(
                label,
                1,
                cfg.iters(7),
                slice.len(),
                || {
                    let mut p = 0;
                    let mut total_fields = 0usize;
                    while p < slice.len() {
                        let end = CSV.row_end(slice, p);
                        let body = split_ending(&slice[p..end]).0;
                        total_fields += CSV.fields(body).len();
                        p = end;
                    }
                    black_box(total_fields);
                },
                res,
                base,
            );
        }
    }

    let plain_field = b"2026-01-15T12:00:00Z";
    let quoted_simple = b"\"100 Main St, Apt 42, Suite B\"";
    let quoted_escaped = b"\"Line 1 for 12345, with \"\"quoted\"\" text\nLine 2 continuation\"";

    for (label, raw) in [
        ("format/decode_plain_100k", plain_field.as_slice()),
        ("format/decode_quoted_simple_100k", quoted_simple.as_slice()),
        (
            "format/decode_quoted_escaped_100k",
            quoted_escaped.as_slice(),
        ),
    ] {
        if cfg.matches(label) {
            measure(
                label,
                2,
                cfg.iters(25),
                raw.len() * 100_000,
                || {
                    let mut acc = 0usize;
                    for _ in 0..100_000 {
                        acc += CSV.decode(black_box(raw)).len();
                    }
                    black_box(acc);
                },
                res,
                base,
            );
        }
    }

    let enc_plain = "2026-01-15T12:00:00Z";
    let enc_quoted = "Line 1 for 12345, with \"quoted\" text\nLine 2 continuation";
    for (label, val) in [
        ("format/encode_plain_100k", enc_plain),
        ("format/encode_quoted_100k", enc_quoted),
    ] {
        if cfg.matches(label) {
            measure(
                label,
                2,
                cfg.iters(25),
                val.len() * 100_000,
                || {
                    let mut acc = 0usize;
                    for _ in 0..100_000 {
                        acc += CSV.encode(black_box(val)).unwrap().len();
                    }
                    black_box(acc);
                },
                res,
                base,
            );
        }
    }

    Ok(())
}

fn run_table_suite(
    cfg: &Config,
    fx: &Fixtures,
    res: &mut BTreeMap<String, BenchEntry>,
    base: &BTreeMap<String, BenchEntry>,
) -> Result<()> {
    let any_table = [
        "table/reveal_rows_40",
        "table/rows_in_40",
        "table/edits_undo_redo",
        "table/write_",
    ]
    .iter()
    .any(|p| cfg.matches(p) || cfg.filter.as_deref().is_some_and(|f| f.contains("table")));
    if !any_table {
        return Ok(());
    }

    let simple_bytes = fs::metadata(&fx.simple)?.len() as usize;
    let quoted_bytes = fs::metadata(&fx.quoted)?.len() as usize;

    let mut table = Table::new(open_indexed(&fx.simple)?);
    let total = table.rows();

    let name = "table/reveal_rows_40/simple_100mb";
    if cfg.matches(name) {
        let starts: Vec<usize> = (0..100)
            .map(|i| (i * 10_000 + 250) % (total - 50))
            .collect();
        measure(
            name,
            1,
            cfg.iters(15),
            0,
            || {
                for &r in &starts {
                    table.reveal_rows(r..r + 40);
                }
                black_box(table.cols().len());
            },
            res,
            base,
        );
    }

    let name = "table/rows_in_40/simple_100mb";
    if cfg.matches(name) {
        let starts: Vec<usize> = (0..100)
            .map(|i| (i * 10_000 + 250) % (total - 50))
            .collect();
        let cols: Vec<_> = table.cols().to_vec();
        measure(
            name,
            1,
            cfg.iters(15),
            0,
            || {
                let mut acc = 0usize;
                for &r in &starts {
                    for row in table.rows_in(r..r + 40) {
                        for &c in &cols {
                            acc += row.preview(c, 256).len();
                        }
                    }
                }
                black_box(acc);
            },
            res,
            base,
        );
    }

    let name = "table/edits_undo_redo/simple_100mb";
    if cfg.matches(name) {
        measure(
            name,
            1,
            cfg.iters(15),
            0,
            || {
                for i in 0..500 {
                    table.set((i * 1000) % total, i % 12, format!("val_{i}"));
                }
                for i in 0..25 {
                    table.insert_rows(i * 500, 0, vec![vec!["a".into(), "b".into()]]);
                }
                for i in 0..25 {
                    table.delete_rows(i * 500..i * 500 + 1);
                }
                while table.undo() {}
                while table.redo() {}
                while table.undo() {}
                black_box(table.rows());
            },
            res,
            base,
        );
    }

    let name = "table/write_unmodified/simple_100mb";
    if cfg.matches(name) {
        measure(
            name,
            1,
            cfg.iters(7),
            simple_bytes,
            || {
                let mut out = BufWriter::with_capacity(1 << 20, std::io::sink());
                table.write(&mut out).unwrap();
                out.flush().unwrap();
            },
            res,
            base,
        );
    }

    let name = "table/write_1edit/simple_100mb";
    if cfg.matches(name) {
        table.set(500_000, 2, "EditedCity".into());
        measure(
            name,
            1,
            cfg.iters(7),
            simple_bytes,
            || {
                let mut out = BufWriter::with_capacity(1 << 20, std::io::sink());
                table.write(&mut out).unwrap();
                out.flush().unwrap();
            },
            res,
            base,
        );
        table.undo();
    }

    let name = "table/write_1pct_edited/simple_100mb";
    if cfg.matches(name) {
        for r in (0..total).step_by(100) {
            table.set(r, 4, "updated".into());
        }
        measure(
            name,
            1,
            cfg.iters(5),
            simple_bytes,
            || {
                let mut out = BufWriter::with_capacity(1 << 20, std::io::sink());
                table.write(&mut out).unwrap();
                out.flush().unwrap();
            },
            res,
            base,
        );
        while table.undo() {}
    }

    let name = "table/write_col_deleted/simple_100mb";
    if cfg.matches(name) {
        table.delete_cols(5..6);
        measure(
            name,
            1,
            cfg.iters(5),
            simple_bytes,
            || {
                let mut out = BufWriter::with_capacity(1 << 20, std::io::sink());
                table.write(&mut out).unwrap();
                out.flush().unwrap();
            },
            res,
            base,
        );
        table.undo();
    }

    let name = "table/write_1edit/quoted_60mb";
    if cfg.matches(name) {
        let mut qt = Table::new(open_indexed(&fx.quoted)?);
        qt.set(150_000, 1, "Edited, \"quoted\"".into());
        measure(
            name,
            1,
            cfg.iters(7),
            quoted_bytes,
            || {
                let mut out = BufWriter::with_capacity(1 << 20, std::io::sink());
                qt.write(&mut out).unwrap();
                out.flush().unwrap();
            },
            res,
            base,
        );
    }

    Ok(())
}

fn run_search_suite(
    cfg: &Config,
    fx: &Fixtures,
    res: &mut BTreeMap<String, BenchEntry>,
    base: &BTreeMap<String, BenchEntry>,
) -> Result<()> {
    let simple_benches = [
        (
            "search/literal_cs/simple_100mb",
            "NEEDLE_LAST_ROW_TAG",
            true,
            true,
        ),
        (
            "search/literal_ci/simple_100mb",
            "needle_last_row_tag",
            true,
            true,
        ),
        (
            "search/regex/simple_100mb",
            "NEEDLE_[A-Z]+_ROW_TAG",
            true,
            true,
        ),
        (
            "search/no_match/simple_100mb",
            "ZZZ_NO_MATCH_999",
            true,
            false,
        ),
        (
            "search/backward_early/simple_100mb",
            "NEEDLE_LAST_ROW_TAG",
            false,
            true,
        ),
        (
            "search/backward_no_match/simple_100mb",
            "ZZZ_NO_MATCH_999",
            false,
            false,
        ),
    ];
    if simple_benches.iter().any(|(n, ..)| cfg.matches(n)) {
        let bytes = fs::metadata(&fx.simple)?.len() as usize;
        let table = Table::new(open_indexed(&fx.simple)?);
        let last = table.rows() - 1;
        for (name, pat, forward, expect_found) in simple_benches {
            if !cfg.matches(name) {
                continue;
            }
            let start = if forward {
                Pos { row: 1, col: 0 }
            } else {
                Pos { row: last, col: 11 }
            };
            let is_early = name.contains("backward_early");
            measure(
                name,
                1,
                cfg.iters(7),
                if is_early { 0 } else { bytes },
                || {
                    let hit = run_search_to_completion(&table, pat, forward, start).unwrap();
                    assert_eq!(hit.is_some(), expect_found, "{name} match mismatch");
                    black_box(hit);
                },
                res,
                base,
            );
        }
    }

    let quoted_benches = [
        ("search/literal_cs/quoted_60mb", "NEEDLE_QUOTED_END", true),
        ("search/literal_ci/quoted_60mb", "needle_quoted_end", true),
        ("search/quoted_escape/quoted_60mb", "Item \"#299990\"", true),
        ("search/no_match/quoted_60mb", "ZZZ_NO_MATCH_999", false),
    ];
    if quoted_benches.iter().any(|(n, ..)| cfg.matches(n)) {
        let bytes = fs::metadata(&fx.quoted)?.len() as usize;
        let table = Table::new(open_indexed(&fx.quoted)?);
        for (name, pat, expect_found) in quoted_benches {
            if !cfg.matches(name) {
                continue;
            }
            measure(
                name,
                1,
                cfg.iters(7),
                bytes,
                || {
                    let hit = run_search_to_completion(&table, pat, true, Pos { row: 1, col: 0 })
                        .unwrap();
                    assert_eq!(hit.is_some(), expect_found, "{name} match mismatch");
                    black_box(hit);
                },
                res,
                base,
            );
        }
    }

    let wide_benches = [
        ("search/literal_cs/wide_60mb", "NEEDLE_WIDE_END", true),
        ("search/literal_ci/wide_60mb", "needle_wide_end", true),
    ];
    if wide_benches.iter().any(|(n, ..)| cfg.matches(n)) {
        let bytes = fs::metadata(&fx.wide)?.len() as usize;
        let table = Table::new(open_indexed(&fx.wide)?);
        for (name, pat, expect_found) in wide_benches {
            if !cfg.matches(name) {
                continue;
            }
            measure(
                name,
                1,
                cfg.iters(7),
                bytes,
                || {
                    let hit = run_search_to_completion(&table, pat, true, Pos { row: 1, col: 0 })
                        .unwrap();
                    assert_eq!(hit.is_some(), expect_found, "{name} match mismatch");
                    black_box(hit);
                },
                res,
                base,
            );
        }
    }

    Ok(())
}

fn bench_frames(
    name: &str,
    frames: usize,
    mut step: impl FnMut(&mut Terminal<TestBackend>, &mut View, &mut App),
    mut app: App,
    res: &mut BTreeMap<String, BenchEntry>,
    base: &BTreeMap<String, BenchEntry>,
) -> Result<()> {
    let mut terminal = Terminal::new(TestBackend::new(160, 40))?;
    let mut view = View::default();
    // Warmup 5 frames
    for _ in 0..5 {
        step(&mut terminal, &mut view, &mut app);
    }
    let mut samples = Vec::with_capacity(frames);
    for _ in 0..frames {
        let t0 = Instant::now();
        step(&mut terminal, &mut view, &mut app);
        samples.push(t0.elapsed());
    }
    samples.sort_unstable();
    let entry = BenchEntry {
        median_us: percentile(&samples, 0.50),
        p95_us: percentile(&samples, 0.95),
        bytes: 0,
    };
    print_row(name, &entry, base.get(name));
    res.insert(name.to_string(), entry);
    Ok(())
}

fn run_ui_suite(
    cfg: &Config,
    fx: &Fixtures,
    res: &mut BTreeMap<String, BenchEntry>,
    base: &BTreeMap<String, BenchEntry>,
) -> Result<()> {
    let frames = if cfg.quick { 40 } else { 100 };

    let name = "ui/draw_cold/simple_100mb";
    if cfg.matches(name) {
        let mut app = App::new(
            Table::new(open_indexed(&fx.simple)?),
            Some(fx.simple.clone()),
            true,
            None,
        );
        let mut terminal = Terminal::new(TestBackend::new(160, 40))?;
        measure(
            name,
            2,
            cfg.iters(30),
            0,
            || {
                let mut view = View::default();
                terminal.draw(|f| view.draw(f, &mut app)).unwrap();
                black_box(terminal.backend().buffer().area.width);
            },
            res,
            base,
        );
    }

    let name = "ui/draw_steady/simple_100mb";
    if cfg.matches(name) {
        let app = App::new(
            Table::new(open_indexed(&fx.simple)?),
            Some(fx.simple.clone()),
            true,
            None,
        );
        bench_frames(
            name,
            frames,
            |term, view, app| {
                term.draw(|f| view.draw(f, app)).unwrap();
            },
            app,
            res,
            base,
        )?;
    }

    let name = "ui/draw_scroll_v/simple_100mb";
    if cfg.matches(name) {
        let mut app = App::new(
            Table::new(open_indexed(&fx.simple)?),
            Some(fx.simple.clone()),
            true,
            None,
        );
        // Start near a stride boundary (row 200) so vertical scroll crosses 255/256.
        app.cursor = Pos { row: 200, col: 0 };
        bench_frames(
            name,
            frames,
            |term, view, app| {
                app.handle(&Event::Key(KeyEvent::from(KeyCode::Char('j'))));
                term.draw(|f| view.draw(f, app)).unwrap();
            },
            app,
            res,
            base,
        )?;
    }

    let name = "ui/draw_scroll_v/quoted_60mb";
    if cfg.matches(name) {
        let mut app = App::new(
            Table::new(open_indexed(&fx.quoted)?),
            Some(fx.quoted.clone()),
            true,
            None,
        );
        app.cursor = Pos { row: 200, col: 0 };
        bench_frames(
            name,
            frames,
            |term, view, app| {
                app.handle(&Event::Key(KeyEvent::from(KeyCode::Char('j'))));
                term.draw(|f| view.draw(f, app)).unwrap();
            },
            app,
            res,
            base,
        )?;
    }

    let name = "ui/draw_scroll_h/wide_60mb";
    if cfg.matches(name) {
        let app = App::new(
            Table::new(open_indexed(&fx.wide)?),
            Some(fx.wide.clone()),
            true,
            None,
        );
        bench_frames(
            name,
            frames,
            |term, view, app| {
                app.handle(&Event::Key(KeyEvent::from(KeyCode::Char('l'))));
                term.draw(|f| view.draw(f, app)).unwrap();
            },
            app,
            res,
            base,
        )?;
    }

    let name = "ui/draw_unicode/unicode_20mb";
    if cfg.matches(name) {
        let mut app = App::new(
            Table::new(open_indexed(&fx.unicode)?),
            Some(fx.unicode.clone()),
            true,
            None,
        );
        app.cursor = Pos { row: 200, col: 0 };
        bench_frames(
            name,
            frames,
            |term, view, app| {
                app.handle(&Event::Key(KeyEvent::from(KeyCode::Char('j'))));
                term.draw(|f| view.draw(f, app)).unwrap();
            },
            app,
            res,
            base,
        )?;
    }

    Ok(())
}

fn run_query_suite(
    cfg: &Config,
    fx: &Fixtures,
    res: &mut BTreeMap<String, BenchEntry>,
    base: &BTreeMap<String, BenchEntry>,
) -> Result<()> {
    let any_query = [
        "query/unmodified_group_by/simple_100mb",
        "query/unmodified_repeat_count/simple_100mb",
        "query/unmodified_group_by/quoted_60mb",
        "query/modified_snapshot_count/simple_100mb",
    ]
    .iter()
    .any(|n| cfg.matches(n));
    if !any_query {
        return Ok(());
    }

    let simple_bytes = fs::metadata(&fx.simple)?.len() as usize;
    let quoted_bytes = fs::metadata(&fx.quoted)?.len() as usize;

    if cfg.matches("query/unmodified_group_by/simple_100mb")
        || cfg.matches("query/unmodified_repeat_count/simple_100mb")
        || cfg.matches("query/modified_snapshot_count/simple_100mb")
    {
        let mut table = Table::new(open_indexed(&fx.simple)?);

        let name = "query/unmodified_group_by/simple_100mb";
        if cfg.matches(name) {
            measure(
                name,
                1,
                cfg.iters(5),
                simple_bytes,
                || {
                    let q = Query::start(
                        &table,
                        Some(&fx.simple),
                        true,
                        "select city, count(*) from this group by city",
                    )
                    .unwrap();
                    let src = q.finish().unwrap();
                    src.wait_until_indexed();
                    black_box(src.rows());
                },
                res,
                base,
            );
        }

        let name = "query/unmodified_repeat_count/simple_100mb";
        if cfg.matches(name) {
            measure(
                name,
                1,
                cfg.iters(5),
                simple_bytes,
                || {
                    let q =
                        Query::start(&table, Some(&fx.simple), true, "select count(*) from this")
                            .unwrap();
                    let src = q.finish().unwrap();
                    src.wait_until_indexed();
                    black_box(src.rows());
                },
                res,
                base,
            );
        }

        let name = "query/modified_snapshot_count/simple_100mb";
        if cfg.matches(name) {
            table.set(1, 2, "EditedCity".into());
            measure(
                name,
                1,
                cfg.iters(3),
                simple_bytes,
                || {
                    let q = Query::start(&table, None, true, "select count(*) from this").unwrap();
                    let src = q.finish().unwrap();
                    src.wait_until_indexed();
                    black_box(src.rows());
                },
                res,
                base,
            );
        }
    }

    let name = "query/unmodified_group_by/quoted_60mb";
    if cfg.matches(name) {
        let table = Table::new(open_indexed(&fx.quoted)?);
        measure(
            name,
            1,
            cfg.iters(5),
            quoted_bytes,
            || {
                let q = Query::start(
                    &table,
                    Some(&fx.quoted),
                    true,
                    "select rating, count(*) from this group by rating",
                )
                .unwrap();
                let src = q.finish().unwrap();
                src.wait_until_indexed();
                black_box(src.rows());
            },
            res,
            base,
        );
    }

    Ok(())
}

fn save_json(path: &Path, results: &BTreeMap<String, BenchEntry>) -> Result<()> {
    let mut out = String::from("{\n");
    for (i, (k, v)) in results.iter().enumerate() {
        let comma = if i + 1 < results.len() { "," } else { "" };
        out.push_str(&format!(
            "  \"{k}\": {{\"median_us\": {:.3}, \"p95_us\": {:.3}, \"bytes\": {}}}{comma}\n",
            v.median_us, v.p95_us, v.bytes
        ));
    }
    out.push_str("}\n");
    fs::write(path, out)?;
    Ok(())
}

fn load_json(path: &Path) -> Result<BTreeMap<String, BenchEntry>> {
    let text = fs::read_to_string(path)
        .with_context(|| format!("cannot read baseline {}", path.display()))?;
    let mut map = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim().trim_end_matches(',');
        if !line.starts_with('"') {
            continue;
        }
        let Some((key_part, val_part)) = line.split_once(':') else {
            continue;
        };
        let key = key_part.trim().trim_matches('"').to_string();
        let median_us = extract_f64(val_part, "\"median_us\":")?;
        let p95_us = extract_f64(val_part, "\"p95_us\":")?;
        let bytes = extract_f64(val_part, "\"bytes\":")? as usize;
        map.insert(
            key,
            BenchEntry {
                median_us,
                p95_us,
                bytes,
            },
        );
    }
    Ok(map)
}

fn extract_f64(haystack: &str, needle: &str) -> Result<f64> {
    let pos = haystack
        .find(needle)
        .with_context(|| format!("missing {needle} in {haystack}"))?;
    let rest = haystack[pos + needle.len()..].trim_start();
    let end = rest
        .find(|c: char| !c.is_ascii_digit() && c != '.' && c != '-' && c != 'e' && c != 'E')
        .unwrap_or(rest.len());
    Ok(rest[..end].parse()?)
}

fn main() -> Result<()> {
    let cfg = Config::parse()?;
    let baseline = match &cfg.compare {
        Some(path) => load_json(path)?,
        None => BTreeMap::new(),
    };
    let fx = Fixtures::ensure(cfg.regen)?;
    let mut results = BTreeMap::new();

    println!(
        "csview benchmark suite (fixtures in {FIXTURE_DIR}: simple={:.1}MB, quoted={:.1}MB, wide={:.1}MB, unicode={:.1}MB)",
        fs::metadata(&fx.simple)?.len() as f64 / 1e6,
        fs::metadata(&fx.quoted)?.len() as f64 / 1e6,
        fs::metadata(&fx.wide)?.len() as f64 / 1e6,
        fs::metadata(&fx.unicode)?.len() as f64 / 1e6,
    );
    println!("{}", "-".repeat(100));

    run_source_suite(&cfg, &fx, &mut results, &baseline)?;
    run_format_suite(&cfg, &fx, &mut results, &baseline)?;
    run_table_suite(&cfg, &fx, &mut results, &baseline)?;
    run_search_suite(&cfg, &fx, &mut results, &baseline)?;
    run_ui_suite(&cfg, &fx, &mut results, &baseline)?;
    run_query_suite(&cfg, &fx, &mut results, &baseline)?;

    if let Some(path) = &cfg.save_baseline {
        save_json(path, &results)?;
        println!(
            "\nSaved baseline ({} benchmarks) to {}",
            results.len(),
            path.display()
        );
    }

    Ok(())
}
