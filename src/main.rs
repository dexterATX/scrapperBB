use scrapperv1::bootstrap::{read_json, run_bootstrap_capture, ArtifactError, CaptureError};
use scrapperv1::config::{warn_ignored_reference_env, AppConfig};
use scrapperv1::export::write_leads;
use scrapperv1::http::HttpError;
use scrapperv1::operator_log::{
    doc_id_suffix, env_verbose, listing_id_prefix, search_url_for_stderr,
};
use scrapperv1::pipeline::{
    build_search_url_from_query_location, is_full_search_url, run_full_scrape,
    run_full_scrape_parallel, run_harvest_for_artifact_path, OrchestratorError,
};
use std::path::Path;
use std::time::Instant;

fn main() {
    warn_ignored_reference_env();
    let code = match run() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("scrape: {}", e.operator_message());
            if std::env::var_os("SCRAPE_DEBUG_HTTP").is_some() {
                let http_err = match &e {
                    CliError::Http(h) => Some(h),
                    CliError::Orchestrator(scrapperv1::pipeline::OrchestratorError::Http(h)) => {
                        Some(h)
                    }
                    _ => None,
                };
                if let Some(h) = http_err {
                    if let Some(detail) = h.debug_detail() {
                        eprintln!("scrape debug: {detail}");
                    }
                }
            }
            e.exit_code()
        }
    };
    std::process::exit(code);
}

#[derive(Debug)]
enum CliError {
    Capture(CaptureError),
    Artifact(ArtifactError),
    Http(HttpError),
    Orchestrator(OrchestratorError),
}

impl CliError {
    fn exit_code(&self) -> i32 {
        match self {
            CliError::Capture(e) => e.exit_code(),
            CliError::Artifact(e) => e.exit_code(),
            CliError::Http(e) => e.exit_code(),
            CliError::Orchestrator(e) => e.exit_code(),
        }
    }
}

impl CliError {
    fn operator_message(&self) -> String {
        match self {
            CliError::Capture(e) => e.to_string(),
            CliError::Artifact(e) => e.to_string(),
            CliError::Http(e) => e.operator_message(),
            CliError::Orchestrator(e) => e.to_string(),
        }
    }
}

#[derive(Debug, Clone)]
struct ParsedCli {
    command: CliCommand,
}

#[derive(Debug, Clone)]
enum CliCommand {
    BootstrapOnly { search_url: String },
    BootstrapInspect { path: String },
    HttpOnly { path: String },
    FullScrape {
        search_url: String,
        max_pages: Option<u32>,
    },
}

fn run() -> Result<(), CliError> {
    let parsed = parse_cli(std::env::args().skip(1).collect())?;
    let config = AppConfig::load();

    match parsed.command {
        CliCommand::BootstrapInspect { path } => {
            let artifact = read_json(Path::new(&path)).map_err(CliError::Artifact)?;
            eprintln!("bootstrap artifact loaded: {path}");
            eprintln!("  docId: {}", doc_id_suffix(&artifact.doc_id));
            eprintln!("  friendlyName: {}", artifact.friendly_name);
            eprintln!("  page1ListingCount: {}", artifact.page1_listing_count);
            eprintln!(
                "  searchUrl: {}",
                search_url_for_stderr(&artifact.search_url)
            );
            Ok(())
        }
        CliCommand::BootstrapOnly { search_url } => {
            if config.lightpanda_ws.is_none() {
                return Err(CliError::Capture(CaptureError::NoWs));
            }
            let rt = tokio::runtime::Runtime::new().map_err(|e| {
                CliError::Capture(CaptureError::CaptureFailed(format!("tokio runtime: {e}")))
            })?;
            let path = rt
                .block_on(run_bootstrap_capture(&config, &search_url))
                .map_err(CliError::Capture)?;
            eprintln!("bootstrap artifact written: {}", path.display());
            if env_verbose() {
                eprintln!(
                    "  sibling page-1: {}",
                    path.parent()
                        .map(|d| d.join("response_page1.json"))
                        .unwrap_or_else(|| std::path::PathBuf::from("response_page1.json"))
                        .display()
                );
            }
            Ok(())
        }
        CliCommand::HttpOnly { path } => run_http_only(Path::new(&path)),
        CliCommand::FullScrape {
            search_url,
            max_pages,
        } => run_full_scrape_cli(&config, &search_url, max_pages),
    }
}

fn run_full_scrape_cli(
    config: &AppConfig,
    search_url: &str,
    max_pages: Option<u32>,
) -> Result<(), CliError> {
    let rt = tokio::runtime::Runtime::new().map_err(|e| {
        CliError::Http(HttpError::Build(format!("tokio runtime: {e}")))
    })?;
    let parallel = !config.scrape.price_buckets.is_empty();
    if parallel {
        eprintln!(
            "scrape: parallel mode ({} price buckets)",
            config.scrape.price_buckets.len()
        );
    }
    let fut = async {
        if parallel {
            run_full_scrape_parallel(config, search_url, max_pages).await
        } else {
            run_full_scrape(config, search_url, max_pages).await
        }
    };
    let started = Instant::now();
    let result = rt.block_on(fut).map_err(CliError::Orchestrator)?;

    print_harvest_summary("scrape", &result.output, &result.export_paths, started.elapsed());
    if env_verbose() {
        eprintln!(
            "  bootstrap artifact: {}",
            result.bootstrap_path.display()
        );
    }
    Ok(())
}

fn run_http_only(artifact_path: &Path) -> Result<(), CliError> {
    let config = AppConfig::load();
    let rt = tokio::runtime::Runtime::new()
        .map_err(|e| CliError::Http(HttpError::Build(format!("tokio runtime: {e}"))))?;

    let started = Instant::now();
    let (output, export_paths) = rt
        .block_on(run_harvest_for_artifact_path(
            &config,
            &config.scrape,
            artifact_path,
        ))
        .map_err(CliError::Orchestrator)?;

    write_leads(&output, &export_paths).map_err(|e| {
        CliError::Http(HttpError::Build(format!("export write failed: {e}")))
    })?;

    print_harvest_summary("http-only", &output, &export_paths, started.elapsed());
    Ok(())
}

fn print_harvest_summary(
    mode: &str,
    output: &scrapperv1::parse::ScrapeOutput,
    export_paths: &scrapperv1::export::ExportPaths,
    elapsed: std::time::Duration,
) {
    let secs = elapsed.as_secs_f64().max(0.001);
    let per_sec = output.count as f64 / secs;
    eprintln!(
        "{mode}: wrote {} listings to {} in {secs:.1}s ({per_sec:.1} listings/s)",
        output.count,
        export_paths.json.display()
    );
    if env_verbose() {
        eprintln!(
            "{mode}: done — {} unique listings (query={} location={})",
            output.count, output.query, output.location
        );
    } else {
        eprintln!(
            "{mode}: done — {} unique listings ({})",
            output.count,
            search_url_for_stderr(&output.url)
        );
    }
    if let Some(sample) = output.listings.first() {
        if env_verbose() {
            eprintln!(
                "  sample: id={} title={:?} price={:?}",
                sample.id, sample.title, sample.price
            );
        } else {
            eprintln!(
                "  sample: id={} ({} total listings; set SCRAPE_VERBOSE=1 for title/price)",
                listing_id_prefix(&sample.id),
                output.count
            );
        }
    }
}

fn parse_cli(mut args: Vec<String>) -> Result<ParsedCli, CliError> {
    let max_pages = take_max_pages_flag(&mut args);
    if args.is_empty() {
        print_usage();
        return Err(CliError::Capture(CaptureError::Usage("missing arguments".into())));
    }

    match args[0].as_str() {
        "--bootstrap" => {
            let path = args.get(1).ok_or_else(|| usage("usage: scrape --bootstrap <path>"))?;
            Ok(ParsedCli {
                command: CliCommand::BootstrapInspect {
                    path: path.clone(),
                },
            })
        }
        "--bootstrap-only" => {
            let url = args.get(1).ok_or_else(|| {
                usage("usage: scrape --bootstrap-only \"<marketplace search URL>\"")
            })?;
            Ok(ParsedCli {
                command: CliCommand::BootstrapOnly {
                    search_url: url.clone(),
                },
            })
        }
        "--http-only" => {
            let path = args.get(1).ok_or_else(|| usage("usage: scrape --http-only <bootstrap.json>"))?;
            Ok(ParsedCli {
                command: CliCommand::HttpOnly {
                    path: path.clone(),
                },
            })
        }
        "--max-pages" => Err(usage(
            "usage: scrape [--max-pages N] \"<url>\" [N]  or  scrape [--max-pages N] <query> <location> [N]",
        )),
        flag if flag.starts_with("--") => Err(usage(&format!("unknown flag: {flag}"))),
        _ => parse_full_scrape_positional(&args, max_pages),
    }
}

fn parse_full_scrape_positional(
    args: &[String],
    max_pages_flag: Option<u32>,
) -> Result<ParsedCli, CliError> {
    let positional_max = args.last().and_then(|a| a.parse::<u32>().ok());
    let positional: Vec<&str> = if positional_max.is_some() && args.len() > 1 {
        args[..args.len() - 1].iter().map(String::as_str).collect()
    } else {
        args.iter().map(String::as_str).collect()
    };
    let max_pages = max_pages_flag.or(positional_max);

    let search_url = match positional.len() {
        1 if is_full_search_url(positional[0]) => positional[0].to_string(),
        2 if !is_full_search_url(positional[0]) => {
            let config = AppConfig::load();
            build_search_url_from_query_location(&config, positional[0], positional[1])
        }
        1 => {
            return Err(usage(
                "single argument must be a full facebook.com marketplace search URL, or pass query and location",
            ));
        }
        _ => {
            return Err(usage(
                "usage: scrape [--max-pages N] \"<url>\" [N]  |  scrape [--max-pages N] <query> <location> [N]",
            ));
        }
    };

    Ok(ParsedCli {
        command: CliCommand::FullScrape {
            search_url,
            max_pages,
        },
    })
}

fn take_max_pages_flag(args: &mut Vec<String>) -> Option<u32> {
    let mut out = None;
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--max-pages" {
            let n = args.get(i + 1).and_then(|v| v.parse().ok());
            if n.is_none() {
                return out;
            }
            out = n;
            args.remove(i + 1);
            args.remove(i);
            continue;
        }
        i += 1;
    }
    out
}

fn usage(msg: &str) -> CliError {
    CliError::Capture(CaptureError::Usage(msg.into()))
}

fn print_usage() {
    eprintln!("Usage:");
    eprintln!("  scrape [--max-pages N] \"<full marketplace search URL>\" [N]");
    eprintln!("  scrape [--max-pages N] <query> <location> [N]");
    eprintln!("  scrape --bootstrap-only \"<full marketplace search URL>\"");
    eprintln!("  scrape --bootstrap <path-to-bootstrap.json>");
    eprintln!("  scrape --http-only <path-to-bootstrap.json>");
    eprintln!();
    eprintln!("Positional N sets SCRAPE_MAX_PAGES (GraphQL pages), not SCRAPE_HARD_CAP listings.");
    eprintln!("Examples:");
    eprintln!(
        "  scrape \"https://www.facebook.com/marketplace/largo/search?query=dewalt\" 200"
    );
    eprintln!("  scrape --max-pages 50 dewalt largo");
    eprintln!("  SCRAPE_USE_SEARCH_TEMPLATE=1 scrape gold 103095296397919");
    eprintln!(
        "  scrape --bootstrap-only \"https://www.facebook.com/marketplace/largo/search?query=dewalt\""
    );
    eprintln!("  scrape --http-only tests/fixtures/bootstrap_artifact_fixture.json");
}

#[cfg(test)]
mod cli_tests {
    use super::*;
    use scrapperv1::http::HttpError;

    #[test]
    fn cli_error_maps_harvest_server_exhausted_to_exit_5() {
        let err = CliError::Http(HttpError::ServerExhausted {
            five_xx: 5,
            limit: 5,
        });
        assert_eq!(err.exit_code(), 5);
    }

    #[test]
    fn parse_mode_a_with_trailing_max_pages() {
        let parsed = parse_cli(vec![
            "https://www.facebook.com/marketplace/largo/search?query=dewalt".into(),
            "200".into(),
        ])
        .unwrap();
        match parsed.command {
            CliCommand::FullScrape {
                max_pages,
                search_url,
            } => {
                assert_eq!(max_pages, Some(200));
                assert!(search_url.contains("query=dewalt"));
            }
            _ => panic!("expected FullScrape"),
        }
    }

    #[test]
    fn parse_mode_b_query_location() {
        let parsed = parse_cli(vec!["dewalt".into(), "largo".into()]).unwrap();
        match parsed.command {
            CliCommand::FullScrape { search_url, .. } => {
                assert!(search_url.contains("/marketplace/largo/search"));
                assert!(search_url.contains("query=dewalt"));
            }
            _ => panic!("expected FullScrape"),
        }
    }

    #[test]
    fn parse_max_pages_flag() {
        let parsed = parse_cli(vec![
            "--max-pages".into(),
            "42".into(),
            "dewalt".into(),
            "largo".into(),
        ])
        .unwrap();
        match parsed.command {
            CliCommand::FullScrape { max_pages, .. } => assert_eq!(max_pages, Some(42)),
            _ => panic!("expected FullScrape"),
        }
    }
}