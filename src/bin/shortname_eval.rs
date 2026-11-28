//! Offline shortname evaluation and benchmarking.
//!
//! Reads a reviewed corpus (JSON Lines) or the node names in a network or
//! node-source JSON file, and reports how the engine and the baselines do at
//! each budget. Labels are only read locally; nothing is written or sent.
use ridgecast::shortname::evaluate::{
    CorpusRecord, DEFAULT_BUDGETS, Method, bench, compare_policies, evaluate_corpus, parse_corpus,
};

const USAGE: &str = "Usage: ridgecast-shortname-eval (--corpus FILE.jsonl | --names FILE.json)
       [--region US-WA] [--budgets 8,12,16,20,24] [--methods ID,ID] [--format md|json|csv]
       [--bench] [--diff METHOD_A METHOD_B --budget N]

Methods: engine/off, engine/prefix, engine/internal-vowels-then-prefix,
         baseline/tail, baseline/middle, baseline/r-inspired";

/// Corpus files are small text; refuse anything that is clearly not one.
const MAX_INPUT_BYTES: u64 = 256 * 1024 * 1024;

fn read(path: &str) -> Result<String, String> {
    let size = std::fs::metadata(path)
        .map_err(|e| format!("{path}: {e}"))?
        .len();
    if size > MAX_INPUT_BYTES {
        return Err(format!("{path}: larger than {MAX_INPUT_BYTES} bytes"));
    }
    std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))
}

/// Every non-empty `nodes[].name` in a network or node-source file.
fn names(path: &str, region: Option<&(String, String)>) -> Result<Vec<CorpusRecord>, String> {
    let value: serde_json::Value =
        serde_json::from_str(&read(path)?).map_err(|e| format!("{path}: {e}"))?;
    let nodes = value
        .get("nodes")
        .and_then(|n| n.as_array())
        .ok_or_else(|| format!("{path}: no `nodes` array"))?;
    Ok(nodes
        .iter()
        .filter_map(|node| node.get("name")?.as_str())
        .filter(|name| !name.trim().is_empty())
        .enumerate()
        .map(|(index, name)| {
            let mut record = CorpusRecord::unreviewed(format!("n{index}"), name);
            record.region = region.cloned();
            record
        })
        .collect())
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut corpus = None;
    let mut names_path = None;
    let mut region = None;
    let mut budgets = DEFAULT_BUDGETS.to_vec();
    let mut methods = Method::ALL.to_vec();
    let mut format = "md".to_string();
    let mut bench_mode = false;
    let mut diff = None;
    let mut diff_budget = None;

    let mut iter = args.iter();
    let value = |iter: &mut std::slice::Iter<String>, flag: &str| {
        iter.next()
            .cloned()
            .ok_or_else(|| format!("{flag} needs a value\n\n{USAGE}"))
    };
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--corpus" => corpus = Some(value(&mut iter, arg)?),
            "--names" => names_path = Some(value(&mut iter, arg)?),
            "--region" => {
                let raw = value(&mut iter, arg)?;
                let (country, admin1) = raw.split_once('-').ok_or("--region looks like US-WA")?;
                region = Some((country.to_string(), admin1.to_string()));
            }
            "--budgets" => {
                budgets = value(&mut iter, arg)?
                    .split(',')
                    .map(|b| b.trim().parse().map_err(|_| format!("bad budget {b:?}")))
                    .collect::<Result<_, _>>()?;
            }
            "--methods" => {
                methods = value(&mut iter, arg)?
                    .split(',')
                    .map(|m| Method::parse(m.trim()).ok_or(format!("unknown method {m:?}")))
                    .collect::<Result<_, _>>()?;
            }
            "--format" => format = value(&mut iter, arg)?,
            "--bench" => bench_mode = true,
            "--diff" => {
                let a = value(&mut iter, arg)?;
                let b = value(&mut iter, arg)?;
                let parse = |m: &str| Method::parse(m).ok_or(format!("unknown method {m:?}"));
                diff = Some((parse(&a)?, parse(&b)?));
            }
            "--budget" => {
                diff_budget = Some(
                    value(&mut iter, arg)?
                        .parse::<usize>()
                        .map_err(|_| "--budget needs a number")?,
                );
            }
            "-h" | "--help" => {
                println!("{USAGE}");
                return Ok(());
            }
            other => return Err(format!("unknown argument {other:?}\n\n{USAGE}")),
        }
    }

    let records = match (corpus, names_path) {
        (Some(path), None) => {
            let mut records = parse_corpus(&read(&path)?).map_err(|e| format!("{path}: {e}"))?;
            if region.is_some() {
                for record in &mut records {
                    record.region = record.region.take().or(region.clone());
                }
            }
            records
        }
        (None, Some(path)) => names(&path, region.as_ref())?,
        _ => {
            return Err(format!(
                "give exactly one of --corpus or --names\n\n{USAGE}"
            ));
        }
    };

    let shortener = ridgecast::shortname::builtin();
    if bench_mode {
        // Times a cold compile of the shipped packs, not the cached builtin.
        let mut failure = None;
        let report = bench(
            || {
                ridgecast::shortname::ShortenerConfig::builtin()
                    .and_then(ridgecast::shortname::Shortener::new)
                    .unwrap_or_else(|error| {
                        failure = Some(error);
                        shortener.clone()
                    })
            },
            &records,
            &budgets,
        );
        if let Some(error) = failure {
            return Err(error.to_string());
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
        );
        return Ok(());
    }
    if let Some((before, after)) = diff {
        let budget = diff_budget.ok_or("--diff needs --budget N")?;
        for change in compare_policies((shortener, before), (shortener, after), &records, budget) {
            println!(
                "{}\t{}\t{}\t{}",
                change.id,
                change.input,
                change.before.as_deref().unwrap_or("<no fit>"),
                change.after.as_deref().unwrap_or("<no fit>")
            );
        }
        return Ok(());
    }

    let report = evaluate_corpus(shortener, &records, &methods, &budgets);
    match format.as_str() {
        "md" => print!("{}", report.to_markdown()),
        "csv" => print!("{}", report.to_csv()),
        "json" => println!(
            "{}",
            serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
        ),
        other => return Err(format!("unknown format {other:?}")),
    }
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(2);
    }
}
