//! `gulfo-server serve ROOT`: serve a directory or URL prefix of Gulfo data (SERVER.md).

use std::sync::Arc;
use std::time::Duration;

use clap::{Parser, Subcommand};
use gulfo_server::{Config, Server, serve};

#[derive(Parser)]
#[command(version, about = "A server for Gulfo files, collections, analyses and libraries")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve ROOT: a directory, or a URL prefix ending in `/` whose files another server
    /// holds. A directory without a gulfo-library.json gets one built in memory.
    Serve {
        root: String,
        /// The address to listen on.
        #[arg(long, default_value = "127.0.0.1:8080")]
        addr: String,
        /// Evaluate library analyses only, not analysis documents clients send.
        #[arg(long)]
        no_custom_analyses: bool,
        /// Don't serve the files themselves (library records excepted): clients must use
        /// the API.
        #[arg(long)]
        no_files: bool,
        /// An origin web pages may call the server from (CORS); `*` for any. Repeatable.
        #[arg(long = "cors-origin")]
        cors_origins: Vec<String>,
        /// The most elements one read may select.
        #[arg(long, default_value_t = 1 << 24)]
        max_elements: usize,
        /// The most values one download (CSV, GeoTIFF and so on) may hold.
        #[arg(long, default_value_t = 1 << 27)]
        max_download: usize,
        /// The largest request body, in bytes.
        #[arg(long, default_value_t = 1 << 20)]
        max_body: usize,
        /// Seconds one request may work.
        #[arg(long, default_value_t = 60.0)]
        timeout: f64,
        /// Requests worked on at once (default: the number of CPUs).
        #[arg(long)]
        concurrency: Option<usize>,
        /// Analyses kept by handle.
        #[arg(long, default_value_t = 256)]
        analysis_cache: usize,
        /// Bytes of decoded chunks kept for later reads (0: none).
        #[arg(long, default_value_t = 1 << 30)]
        chunk_cache: u64,
        /// Bytes of images, grid geometry and so on kept to draw maps with.
        #[arg(long, default_value_t = 512 << 20)]
        map_cache: u64,
        /// Bytes of downloads made as files (GeoTIFF, Parquet, Gulfo) kept on disk.
        #[arg(long, default_value_t = 10 << 30)]
        download_cache: u64,
        /// Seconds such a file is kept after it was last asked for.
        #[arg(long, default_value_t = 3600.0)]
        download_keep: f64,
        /// The directory for temporary files, downloads among them (default: the system's,
        /// which on some systems is in memory).
        #[arg(long)]
        temp_dir: Option<std::path::PathBuf>,
        /// The URL clients reach the server at, such as https://example.org/gulfo/, for the
        /// map service documents that hold URLs (default: taken from each request).
        #[arg(long)]
        public_url: Option<String>,
        /// Seconds between looks for changed files (0: never; SIGHUP still reloads on
        /// Unix). Default: 5 for a directory, 60 for a URL root.
        #[arg(long)]
        watch: Option<f64>,
        /// Seconds clients and caches may reuse GET answers without asking (default: they
        /// ask each time, and get 304 Not Modified while the files are unchanged).
        #[arg(long)]
        max_age: Option<u64>,
        /// Don't serve Gulfo Explorer, the web page that shows the data, at explorer/.
        #[cfg(feature = "explorer")]
        #[arg(long)]
        no_explorer: bool,
        /// Don't offer the public sample datasets in Gulfo Explorer's Open dialog. Browsers get
        /// their list from GitHub Pages.
        #[cfg(feature = "explorer")]
        #[arg(long)]
        no_samples: bool,
        /// A directory of web files to serve at explorer/ over those of the built-in Explorer: a
        /// main.js of your own changes its title, theme, basemaps and so on.
        #[cfg(feature = "explorer")]
        #[arg(long, value_name = "DIR", conflicts_with = "no_explorer")]
        explorer: Option<std::path::PathBuf>,
    },
}

#[tokio::main]
async fn main() {
    let Command::Serve {
        root,
        addr,
        no_custom_analyses,
        no_files,
        cors_origins,
        max_elements,
        max_download,
        max_body,
        timeout,
        concurrency,
        analysis_cache,
        chunk_cache,
        map_cache,
        download_cache,
        download_keep,
        temp_dir,
        public_url,
        watch,
        max_age,
        #[cfg(feature = "explorer")]
        no_explorer,
        #[cfg(feature = "explorer")]
        no_samples,
        #[cfg(feature = "explorer")]
        explorer,
    } = Cli::parse().command;
    gulfo::cache::set_chunk_cache(chunk_cache);
    let mut cfg = Config::new(root);
    cfg.custom_analyses = !no_custom_analyses;
    cfg.files = !no_files;
    cfg.cors_origins = cors_origins;
    cfg.max_elements = max_elements;
    cfg.max_download = max_download;
    cfg.max_body = max_body;
    cfg.timeout = Duration::from_secs_f64(timeout.max(0.001));
    cfg.analysis_cache = analysis_cache;
    let watch = watch.unwrap_or(if gulfo::is_url(&cfg.root) { 60.0 } else { 5.0 });
    cfg.watch = Duration::from_secs_f64(watch.max(0.0));
    cfg.max_age = max_age;
    cfg.map_cache = map_cache;
    cfg.download_cache = download_cache;
    cfg.download_keep = Duration::from_secs_f64(download_keep.max(0.0));
    cfg.temp_dir = temp_dir;
    cfg.public_url = public_url;
    #[cfg(feature = "explorer")]
    {
        use gulfo_server::explorer::Explorer;
        cfg.explorer = match explorer {
            Some(d) => Explorer::Dir(d),
            None if no_explorer => Explorer::Off,
            None => Explorer::Own,
        };
        cfg.samples = !no_samples;
    }
    if let Some(c) = concurrency {
        cfg.concurrency = c;
    }
    let server = match tokio::task::spawn_blocking(move || Server::new(cfg)).await.expect("startup") {
        Ok(s) => Arc::new(s),
        Err(e) => {
            eprintln!("gulfo-server: {e}");
            std::process::exit(1);
        }
    };
    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("gulfo-server: cannot listen on {addr}: {e}");
            std::process::exit(1);
        }
    };
    eprintln!("gulfo-server: serving on http://{}/", listener.local_addr().map_or(addr, |a| a.to_string()));
    if let Err(e) = serve(server, listener).await {
        eprintln!("gulfo-server: {e}");
        std::process::exit(1);
    }
}
