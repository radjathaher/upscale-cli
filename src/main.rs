use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant},
};

const DEFAULT_QUEUE_URL: &str = "https://queue.fal.run";
const DEFAULT_REST_URL: &str = "https://rest.fal.ai";
const DEFAULT_CDN_URL: &str = "https://v3.fal.media";
const DEFAULT_CDN_FALLBACK_URL: &str = "https://fal.media";
const MULTIPART_THRESHOLD: u64 = 100 * 1024 * 1024;
const MULTIPART_CHUNK_SIZE: u64 = 10 * 1024 * 1024;

const ENDPOINT_BYTEDANCE: &str = "fal-ai/bytedance-upscaler/upscale/video";
const ENDPOINT_TOPAZ: &str = "fal-ai/topaz/upscale/video";
const ENDPOINT_FLASHVSR: &str = "fal-ai/flashvsr/upscale/video";
const ENDPOINT_SEEDVR: &str = "fal-ai/seedvr/upscale/video";

#[derive(Debug, Parser)]
#[command(
    name = "upscale",
    version,
    about = "fal.ai video upscaling CLI",
    after_help = r#"Examples:
  upscale video input.mp4 --out upscaled.mp4
  upscale video input.mp4 --model topaz --target 1080p --out topaz.mp4
  upscale benchmark fal-face --video input.mp4 --out-dir ./bench
  upscale pricing --seconds 15 --pretty

Auth:
  Set FAL_KEY in the environment, or provide /run/secrets/FAL_KEY."#
)]
struct Cli {
    #[arg(long, global = true, default_value = DEFAULT_QUEUE_URL)]
    queue_url: String,
    #[arg(long, global = true, default_value = DEFAULT_REST_URL)]
    rest_url: String,
    #[arg(long, global = true, default_value = DEFAULT_CDN_URL)]
    cdn_url: String,
    #[arg(long, global = true, default_value = DEFAULT_CDN_FALLBACK_URL)]
    cdn_fallback_url: String,
    #[arg(long, global = true)]
    pretty: bool,
    #[arg(long, global = true)]
    raw: bool,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    #[command(about = "Upscale one video")]
    Video(VideoArgs),
    #[command(about = "Run paid benchmark suites")]
    Benchmark {
        #[command(subcommand)]
        command: BenchmarkCommand,
    },
    #[command(about = "Queue task operations")]
    Task {
        #[command(subcommand)]
        command: TaskCommand,
    },
    #[command(about = "Print static fal upscaler pricing estimates")]
    Pricing(PricingArgs),
}

#[derive(Debug, Args, Clone)]
struct VideoArgs {
    #[arg(value_name = "INPUT")]
    input: String,
    #[arg(long, value_enum, default_value = "bytedance")]
    model: ModelKind,
    #[arg(long, value_enum, default_value = "1080p")]
    target: Target,
    #[arg(long, value_enum, default_value = "30")]
    fps: Fps,
    #[arg(long, default_value = "aigc", value_enum)]
    bytedance_preset: BytedancePreset,
    #[arg(long, default_value = "standard", value_enum)]
    bytedance_tier: BytedanceTier,
    #[arg(long, default_value = "high", value_enum)]
    bytedance_fidelity: BytedanceFidelity,
    #[arg(long, default_value = "Proteus")]
    topaz_model: String,
    #[arg(
        long,
        help = "Write rendered video here; required unless --no-wait is set"
    )]
    out: Option<PathBuf>,
    #[arg(long, help = "Submit only and print queue metadata")]
    no_wait: bool,
    #[arg(long, default_value_t = 5)]
    poll_interval_secs: u64,
    #[arg(long, default_value_t = 1200)]
    max_wait_secs: u64,
}

#[derive(Debug, Subcommand)]
enum BenchmarkCommand {
    #[command(about = "Face/hair 480p benchmark across fal upscalers")]
    FalFace(FalFaceBenchmarkArgs),
}

#[derive(Debug, Args)]
struct FalFaceBenchmarkArgs {
    #[arg(long)]
    video: String,
    #[arg(long)]
    out_dir: PathBuf,
    #[arg(long, default_value_t = 5)]
    poll_interval_secs: u64,
    #[arg(long, default_value_t = 1800)]
    max_wait_secs: u64,
}

#[derive(Debug, Subcommand)]
enum TaskCommand {
    #[command(about = "Fetch request status")]
    Status(TaskArgs),
    #[command(about = "Wait for request result and optionally download output")]
    Wait(TaskWaitArgs),
}

#[derive(Debug, Args)]
struct TaskArgs {
    #[arg(long)]
    endpoint: String,
    #[arg(long)]
    request_id: String,
}

#[derive(Debug, Args)]
struct TaskWaitArgs {
    #[arg(long)]
    endpoint: String,
    #[arg(long)]
    request_id: String,
    #[arg(long)]
    out: Option<PathBuf>,
    #[arg(long, default_value_t = 5)]
    poll_interval_secs: u64,
    #[arg(long, default_value_t = 1200)]
    max_wait_secs: u64,
}

#[derive(Debug, Args)]
struct PricingArgs {
    #[arg(long, default_value_t = 15.0)]
    seconds: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
enum ModelKind {
    Bytedance,
    Topaz,
    Flashvsr,
    Seedvr,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
enum Target {
    #[value(name = "720p")]
    P720,
    #[value(name = "1080p")]
    P1080,
    #[value(name = "2k")]
    K2,
    #[value(name = "4k")]
    K4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ValueEnum)]
enum Fps {
    #[value(name = "30")]
    Fps30,
    #[value(name = "60")]
    Fps60,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
enum BytedancePreset {
    General,
    Ugc,
    ShortSeries,
    Aigc,
    OldFilm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
enum BytedanceTier {
    Fast,
    Standard,
    Pro,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "snake_case")]
enum BytedanceFidelity {
    High,
    Medium,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct QueueStatus {
    status: String,
    request_id: String,
    #[serde(default)]
    response_url: Option<String>,
    #[serde(default)]
    status_url: Option<String>,
}

#[derive(Debug, Clone)]
struct QueueRef {
    endpoint: String,
    request_id: String,
    response_url: Option<String>,
    status_url: Option<String>,
}

impl QueueRef {
    fn from_status(endpoint: &str, status: &QueueStatus) -> Self {
        Self {
            endpoint: endpoint.to_string(),
            request_id: status.request_id.clone(),
            response_url: status.response_url.clone(),
            status_url: status.status_url.clone(),
        }
    }

    fn from_parts(endpoint: String, request_id: String) -> Self {
        Self {
            endpoint,
            request_id,
            response_url: None,
            status_url: None,
        }
    }
}

#[derive(Debug, Deserialize)]
struct CdnToken {
    token: String,
    token_type: String,
    base_url: String,
}

#[derive(Debug, Clone, Serialize)]
struct InputInfo {
    kind: String,
    source: String,
    resolved_url: String,
}

#[derive(Debug, Serialize)]
struct UpscaleSummary {
    provider: String,
    model: ModelKind,
    endpoint: String,
    request_id: String,
    input: InputInfo,
    target: Target,
    output: Option<PathBuf>,
    video_url: Option<String>,
    estimated_cost: Option<f64>,
    result: Option<Value>,
    elapsed_seconds: f64,
}

struct ApiClient {
    http: Client,
    fal_key: String,
    queue_url: String,
    rest_url: String,
    cdn_url: String,
    cdn_fallback_url: String,
}

fn main() {
    if let Err(err) = run() {
        eprintln!("error: {err:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let api = ApiClient::new(
        cli.queue_url,
        cli.rest_url,
        cli.cdn_url,
        cli.cdn_fallback_url,
    )?;
    match cli.command {
        Commands::Video(args) => {
            let summary = run_video(&api, &args, cli.raw)?;
            print_json(&serde_json::to_value(summary)?, cli.pretty)
        }
        Commands::Benchmark {
            command: BenchmarkCommand::FalFace(args),
        } => {
            let manifest = run_fal_face_benchmark(&api, args)?;
            print_json(&manifest, cli.pretty)
        }
        Commands::Task {
            command: TaskCommand::Status(args),
        } => {
            let status = api.get_status(&QueueRef::from_parts(args.endpoint, args.request_id))?;
            print_json(&status, cli.pretty)
        }
        Commands::Task {
            command: TaskCommand::Wait(args),
        } => {
            let result = api.wait_result(
                &QueueRef::from_parts(args.endpoint.clone(), args.request_id.clone()),
                args.max_wait_secs,
                args.poll_interval_secs,
            )?;
            if let Some(out) = args.out {
                let url = extract_video_url(&result).context("result missing video.url")?;
                api.download_to(&url, &out)?;
                print_json(
                    &json!({"request_id": args.request_id, "out": out, "video_url": url}),
                    cli.pretty,
                )
            } else {
                print_json(&result, cli.pretty)
            }
        }
        Commands::Pricing(args) => print_json(&pricing_table(args.seconds), cli.pretty),
    }
}

fn run_video(api: &ApiClient, args: &VideoArgs, raw: bool) -> Result<UpscaleSummary> {
    if args.out.is_none() && !args.no_wait {
        bail!("--out is required unless --no-wait is set");
    }
    let started = Instant::now();
    let input = resolve_input(api, &args.input)?;
    let input_seconds = local_duration_seconds(&args.input);
    let endpoint = endpoint_for(args.model).to_string();
    let body = payload_for(args.model, args, &input.resolved_url)?;
    eprintln!(
        "upscaling with fal {} -> {}",
        model_label(args.model),
        target_label(args.target)
    );
    let queued = api.submit(&endpoint, body)?;
    if args.no_wait {
        return Ok(UpscaleSummary {
            provider: "fal".into(),
            model: args.model,
            endpoint,
            request_id: queued.request_id.clone(),
            input,
            target: args.target,
            output: None,
            video_url: None,
            estimated_cost: input_seconds.and_then(|s| estimate_cost(args.model, args.target, s)),
            result: Some(serde_json::to_value(queued)?),
            elapsed_seconds: round3(started.elapsed().as_secs_f64()),
        });
    }
    eprintln!("queued {}; polling", queued.request_id);
    let queue_ref = QueueRef::from_status(&endpoint, &queued);
    let result = api.wait_result(&queue_ref, args.max_wait_secs, args.poll_interval_secs)?;
    let video_url = extract_video_url(&result).context("result missing video.url")?;
    let out = args.out.clone().expect("validated");
    api.download_to(&video_url, &out)?;
    let seconds = result_duration_seconds(&result).or(input_seconds);
    Ok(UpscaleSummary {
        provider: "fal".into(),
        model: args.model,
        endpoint,
        request_id: queued.request_id,
        input,
        target: args.target,
        output: Some(out),
        video_url: Some(video_url),
        estimated_cost: seconds.and_then(|s| estimate_cost(args.model, args.target, s)),
        result: if raw { Some(result) } else { None },
        elapsed_seconds: round3(started.elapsed().as_secs_f64()),
    })
}

fn run_fal_face_benchmark(api: &ApiClient, args: FalFaceBenchmarkArgs) -> Result<Value> {
    fs::create_dir_all(&args.out_dir)?;
    let runs = vec![
        ("bytedance-1080p", ModelKind::Bytedance, Target::P1080),
        ("bytedance-2k", ModelKind::Bytedance, Target::K2),
        ("topaz-proteus-1080p", ModelKind::Topaz, Target::P1080),
        ("topaz-proteus-2k", ModelKind::Topaz, Target::K2),
        ("flashvsr-1080p", ModelKind::Flashvsr, Target::P1080),
        ("seedvr-1440p", ModelKind::Seedvr, Target::K2),
    ];
    let mut summaries = Vec::new();
    for (name, model, target) in runs {
        let out = args.out_dir.join(format!("{name}.mp4"));
        eprintln!("benchmark run {name} -> {}", out.display());
        let video_args = VideoArgs {
            input: args.video.clone(),
            model,
            target,
            fps: Fps::Fps30,
            bytedance_preset: BytedancePreset::Aigc,
            bytedance_tier: BytedanceTier::Standard,
            bytedance_fidelity: BytedanceFidelity::High,
            topaz_model: "Proteus".into(),
            out: Some(out),
            no_wait: false,
            poll_interval_secs: args.poll_interval_secs,
            max_wait_secs: args.max_wait_secs,
        };
        summaries.push(serde_json::to_value(run_video(api, &video_args, false)?)?);
    }
    let total_estimated_cost: f64 = summaries
        .iter()
        .filter_map(|v| v.get("estimated_cost").and_then(Value::as_f64))
        .sum();
    let manifest = json!({
        "provider": "fal",
        "suite": "fal-face",
        "input": args.video,
        "out_dir": args.out_dir,
        "total_estimated_cost": round6(total_estimated_cost),
        "runs": summaries,
    });
    fs::write(
        args.out_dir.join("manifest.json"),
        serde_json::to_vec_pretty(&manifest)?,
    )?;
    Ok(manifest)
}

impl ApiClient {
    fn new(
        queue_url: String,
        rest_url: String,
        cdn_url: String,
        cdn_fallback_url: String,
    ) -> Result<Self> {
        Ok(Self {
            http: Client::builder()
                .user_agent(concat!("upscale-cli/", env!("CARGO_PKG_VERSION")))
                .build()?,
            fal_key: read_secret("FAL_KEY")?,
            queue_url,
            rest_url,
            cdn_url,
            cdn_fallback_url,
        })
    }

    fn auth_header(&self) -> String {
        format!("Key {}", self.fal_key)
    }

    fn bearer_header(&self) -> String {
        format!("Bearer {}", self.fal_key)
    }

    fn cdn_token(&self) -> Result<CdnToken> {
        let url = format!(
            "{}/storage/auth/token?storage_type=fal-cdn-v3",
            self.rest_url.trim_end_matches('/')
        );
        let res = self
            .http
            .post(url)
            .header("Authorization", self.auth_header())
            .header("Accept", "application/json")
            .header("Content-Type", "application/json")
            .json(&json!({}))
            .send()?;
        decode(res).and_then(|v| serde_json::from_value(v).context("decode CDN token"))
    }

    fn upload_file(&self, path: &Path) -> Result<String> {
        let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
        let name = path
            .file_name()
            .and_then(|v| v.to_str())
            .unwrap_or("upload.bin")
            .to_string();
        let content_type = mime_for_path(path);
        let mut errors = Vec::new();
        match self.upload_v3(&bytes, &name, content_type, path) {
            Ok(url) => return Ok(url),
            Err(err) => errors.push(format!("fal_v3: {err:#}")),
        }
        match self.upload_cdn(&bytes, &name, content_type) {
            Ok(url) => return Ok(url),
            Err(err) => errors.push(format!("cdn: {err:#}")),
        }
        match self.upload_storage(&bytes, &name, content_type) {
            Ok(url) => return Ok(url),
            Err(err) => errors.push(format!("storage: {err:#}")),
        }
        bail!("all fal upload methods failed: {}", errors.join(" | "))
    }

    fn upload_v3(
        &self,
        bytes: &[u8],
        name: &str,
        content_type: &str,
        path: &Path,
    ) -> Result<String> {
        let token = self.cdn_token()?;
        if fs::metadata(path)?.len() > MULTIPART_THRESHOLD {
            return self.upload_v3_multipart(path, name, content_type, &token);
        }
        let url = format!("{}/files/upload", self.cdn_url.trim_end_matches('/'));
        let res = self
            .http
            .post(url)
            .header(
                "Authorization",
                format!("{} {}", token.token_type, token.token),
            )
            .header("Content-Type", content_type)
            .header("X-Fal-File-Name", name)
            .body(bytes.to_vec())
            .send()?;
        decode(res)?
            .get("access_url")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .context("v3 upload missing access_url")
    }

    fn upload_v3_multipart(
        &self,
        path: &Path,
        name: &str,
        content_type: &str,
        token: &CdnToken,
    ) -> Result<String> {
        let auth = format!("{} {}", token.token_type, token.token);
        let create_url = format!(
            "{}/files/upload/multipart",
            token.base_url.trim_end_matches('/')
        );
        let created = decode(
            self.http
                .post(create_url)
                .header("Authorization", &auth)
                .header("Accept", "application/json")
                .header("Content-Type", content_type)
                .header("X-Fal-File-Name", name)
                .send()?,
        )?;
        let access_url = created
            .get("access_url")
            .and_then(Value::as_str)
            .context("multipart missing access_url")?
            .to_string();
        let upload_id = created
            .get("uploadId")
            .and_then(Value::as_str)
            .context("multipart missing uploadId")?
            .to_string();
        let size = fs::metadata(path)?.len();
        let parts = size.div_ceil(MULTIPART_CHUNK_SIZE);
        let mut file = fs::File::open(path)?;
        let mut part_json = Vec::new();
        for part in 1..=parts {
            let start = (part - 1) * MULTIPART_CHUNK_SIZE;
            file.seek(SeekFrom::Start(start))?;
            let mut buf = vec![0u8; MULTIPART_CHUNK_SIZE.min(size - start) as usize];
            file.read_exact(&mut buf)?;
            let part_url = format!(
                "{}/multipart/{}/{}",
                access_url.trim_end_matches('/'),
                upload_id,
                part
            );
            let res = self
                .http
                .put(part_url)
                .header("Authorization", &auth)
                .header("Content-Type", content_type)
                .header("Accept-Encoding", "identity")
                .body(buf)
                .send()?;
            if !res.status().is_success() {
                bail!("multipart part {} failed: http {}", part, res.status());
            }
            let etag = res
                .headers()
                .get("etag")
                .and_then(|v| v.to_str().ok())
                .context("multipart part missing etag")?
                .to_string();
            part_json.push(json!({"partNumber": part, "etag": etag}));
        }
        let complete_url = format!(
            "{}/multipart/{}/complete",
            access_url.trim_end_matches('/'),
            upload_id
        );
        decode(
            self.http
                .post(complete_url)
                .header("Authorization", auth)
                .json(&json!({"parts": part_json}))
                .send()?,
        )?;
        Ok(access_url)
    }

    fn upload_cdn(&self, bytes: &[u8], name: &str, content_type: &str) -> Result<String> {
        let url = format!(
            "{}/files/upload",
            self.cdn_fallback_url.trim_end_matches('/')
        );
        let res = self
            .http
            .post(url)
            .header("Authorization", self.bearer_header())
            .header("Content-Type", content_type)
            .header("X-Fal-File-Name", name)
            .body(bytes.to_vec())
            .send()?;
        decode(res)?
            .get("access_url")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .context("cdn upload missing access_url")
    }

    fn upload_storage(&self, bytes: &[u8], name: &str, content_type: &str) -> Result<String> {
        let init_url = format!(
            "{}/storage/upload/initiate?storage_type=gcs",
            self.rest_url.trim_end_matches('/')
        );
        let init = decode(
            self.http
                .post(init_url)
                .header("Authorization", self.auth_header())
                .header("Accept", "application/json")
                .header("Content-Type", "application/json")
                .json(&json!({"file_name": name, "content_type": content_type}))
                .send()?,
        )?;
        let upload_url = init
            .get("upload_url")
            .and_then(Value::as_str)
            .context("storage missing upload_url")?;
        let file_url = init
            .get("file_url")
            .and_then(Value::as_str)
            .context("storage missing file_url")?
            .to_string();
        let res = self
            .http
            .put(upload_url)
            .header("Content-Type", content_type)
            .body(bytes.to_vec())
            .send()?;
        if !res.status().is_success() {
            bail!("storage PUT failed: http {}", res.status());
        }
        Ok(file_url)
    }

    fn submit(&self, endpoint: &str, body: Value) -> Result<QueueStatus> {
        let url = format!(
            "{}/{}",
            self.queue_url.trim_end_matches('/'),
            endpoint.trim_matches('/')
        );
        let res = self
            .http
            .post(url)
            .header("Authorization", self.auth_header())
            .json(&body)
            .send()?;
        decode(res).and_then(|v| serde_json::from_value(v).context("decode queue status"))
    }

    fn get_status(&self, queue: &QueueRef) -> Result<Value> {
        let url = queue.status_url.clone().unwrap_or_else(|| {
            format!(
                "{}/{}/requests/{}/status",
                self.queue_url.trim_end_matches('/'),
                queue.endpoint.trim_matches('/'),
                queue.request_id
            )
        });
        decode(
            self.http
                .get(url)
                .header("Authorization", self.auth_header())
                .send()?,
        )
    }

    fn get_result(&self, queue: &QueueRef) -> Result<Value> {
        let url = queue.response_url.clone().unwrap_or_else(|| {
            format!(
                "{}/{}/requests/{}",
                self.queue_url.trim_end_matches('/'),
                queue.endpoint.trim_matches('/'),
                queue.request_id
            )
        });
        decode(
            self.http
                .get(url)
                .header("Authorization", self.auth_header())
                .send()?,
        )
    }

    fn wait_result(
        &self,
        queue: &QueueRef,
        max_wait_secs: u64,
        poll_interval_secs: u64,
    ) -> Result<Value> {
        let start = Instant::now();
        loop {
            let status = self.get_status(queue)?;
            match status.get("status").and_then(Value::as_str) {
                Some("COMPLETED") => return self.get_result(queue),
                Some("FAILED") => bail!("fal task failed: {}", status),
                _ => {
                    if start.elapsed() > Duration::from_secs(max_wait_secs) {
                        bail!("timeout waiting for {}", queue.request_id);
                    }
                    thread::sleep(Duration::from_secs(poll_interval_secs.max(1)));
                }
            }
        }
    }

    fn download_to(&self, url: &str, out: &Path) -> Result<()> {
        let res = self.http.get(url).send()?;
        let status = res.status();
        let bytes = res.bytes()?;
        if !status.is_success() {
            bail!("download failed: http {status}");
        }
        if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        fs::write(out, bytes).with_context(|| format!("write {}", out.display()))
    }
}

fn resolve_input(api: &ApiClient, input: &str) -> Result<InputInfo> {
    if is_url(input) {
        return Ok(InputInfo {
            kind: "url".into(),
            source: input.into(),
            resolved_url: input.into(),
        });
    }
    let path = Path::new(input);
    if !path.is_file() {
        bail!("input must be a local file or http(s) URL: {input}");
    }
    eprintln!("uploading {} ({})", path.display(), mime_for_path(path));
    let url = api.upload_file(path)?;
    Ok(InputInfo {
        kind: "file".into(),
        source: input.into(),
        resolved_url: url,
    })
}

fn payload_for(model: ModelKind, args: &VideoArgs, video_url: &str) -> Result<Value> {
    let payload = match model {
        ModelKind::Bytedance => {
            if args.target == Target::P720 {
                bail!("ByteDance fal upscaler supports --target 1080p|2k|4k, not 720p");
            }
            json!({
                "video_url": video_url,
                "target_fps": fps_label(args.fps),
                "target_resolution": bytedance_target(args.target),
                "enhancement_preset": bytedance_preset_label(args.bytedance_preset),
                "fidelity": bytedance_fidelity_label(args.bytedance_fidelity),
                "enhancement_tier": bytedance_tier_label(args.bytedance_tier),
            })
        }
        ModelKind::Topaz => json!({
            "video_url": video_url,
            "upscale_factor": factor_for_target(args.target),
            "model": args.topaz_model,
            "target_fps": fps_numeric(args.fps),
            "H264_output": true,
        }),
        ModelKind::Flashvsr => json!({
            "video_url": video_url,
            "upscale_factor": factor_for_target(args.target),
            "output_format": "X264 (.mp4)",
            "output_quality": "high",
            "output_write_mode": "balanced",
            "preserve_audio": true,
        }),
        ModelKind::Seedvr => json!({
            "video_url": video_url,
            "upscale_mode": "target",
            "target_resolution": seedvr_target(args.target),
            "output_format": "X264 (.mp4)",
            "output_quality": "high",
            "output_write_mode": "balanced",
        }),
    };
    Ok(payload)
}

fn endpoint_for(model: ModelKind) -> &'static str {
    match model {
        ModelKind::Bytedance => ENDPOINT_BYTEDANCE,
        ModelKind::Topaz => ENDPOINT_TOPAZ,
        ModelKind::Flashvsr => ENDPOINT_FLASHVSR,
        ModelKind::Seedvr => ENDPOINT_SEEDVR,
    }
}

fn target_label(target: Target) -> &'static str {
    match target {
        Target::P720 => "720p",
        Target::P1080 => "1080p",
        Target::K2 => "2k",
        Target::K4 => "4k",
    }
}

fn model_label(model: ModelKind) -> &'static str {
    match model {
        ModelKind::Bytedance => "bytedance",
        ModelKind::Topaz => "topaz",
        ModelKind::Flashvsr => "flashvsr",
        ModelKind::Seedvr => "seedvr",
    }
}

fn fps_label(fps: Fps) -> &'static str {
    match fps {
        Fps::Fps30 => "30fps",
        Fps::Fps60 => "60fps",
    }
}

fn fps_numeric(fps: Fps) -> u32 {
    match fps {
        Fps::Fps30 => 30,
        Fps::Fps60 => 60,
    }
}

fn bytedance_target(target: Target) -> &'static str {
    match target {
        Target::P1080 => "1080p",
        Target::K2 => "2k",
        Target::K4 => "4k",
        Target::P720 => "1080p",
    }
}

fn seedvr_target(target: Target) -> &'static str {
    match target {
        Target::P720 => "720p",
        Target::P1080 => "1080p",
        Target::K2 => "1440p",
        Target::K4 => "2160p",
    }
}

fn bytedance_preset_label(v: BytedancePreset) -> &'static str {
    match v {
        BytedancePreset::General => "general",
        BytedancePreset::Ugc => "ugc",
        BytedancePreset::ShortSeries => "short_series",
        BytedancePreset::Aigc => "aigc",
        BytedancePreset::OldFilm => "old_film",
    }
}

fn bytedance_tier_label(v: BytedanceTier) -> &'static str {
    match v {
        BytedanceTier::Fast => "fast",
        BytedanceTier::Standard => "standard",
        BytedanceTier::Pro => "pro",
    }
}

fn bytedance_fidelity_label(v: BytedanceFidelity) -> &'static str {
    match v {
        BytedanceFidelity::High => "high",
        BytedanceFidelity::Medium => "medium",
    }
}

fn factor_for_target(target: Target) -> f64 {
    match target {
        Target::P720 => 1.5,
        Target::P1080 => 2.0,
        Target::K2 => 3.0,
        Target::K4 => 4.0,
    }
}

fn pricing_table(seconds: f64) -> Value {
    let rows: Vec<_> = [
        (ModelKind::Bytedance, Target::P1080),
        (ModelKind::Bytedance, Target::K2),
        (ModelKind::Bytedance, Target::K4),
        (ModelKind::Topaz, Target::P720),
        (ModelKind::Topaz, Target::P1080),
        (ModelKind::Topaz, Target::K2),
        (ModelKind::Topaz, Target::K4),
        (ModelKind::Flashvsr, Target::P720),
        (ModelKind::Flashvsr, Target::P1080),
        (ModelKind::Flashvsr, Target::K2),
        (ModelKind::Flashvsr, Target::K4),
        (ModelKind::Seedvr, Target::P720),
        (ModelKind::Seedvr, Target::P1080),
        (ModelKind::Seedvr, Target::K2),
        (ModelKind::Seedvr, Target::K4),
    ]
    .into_iter()
    .filter_map(|(model, target)| {
        estimate_cost(model, target, seconds).map(|cost| {
            json!({
                "model": model_label(model),
                "target": target_label(target),
                "seconds": seconds,
                "estimated_cost": round6(cost),
                "usd_per_second": round6(cost / seconds),
            })
        })
    })
    .collect();
    json!({"provider": "fal", "seconds": seconds, "rows": rows})
}

fn estimate_cost(model: ModelKind, target: Target, seconds: f64) -> Option<f64> {
    let rate = match model {
        ModelKind::Bytedance => match target {
            Target::P720 => return None,
            Target::P1080 => 0.0072,
            Target::K2 => 0.0144,
            Target::K4 => 0.0288,
        },
        ModelKind::Topaz => match target {
            Target::P720 => 0.0100,
            Target::P1080 => 0.0200,
            Target::K2 | Target::K4 => 0.0800,
        },
        ModelKind::Flashvsr => megapixels_per_target(target) * 30.0 * 0.0005,
        ModelKind::Seedvr => megapixels_per_target(target) * 30.0 * 0.0010,
    };
    Some(round6(rate * seconds))
}

fn megapixels_per_target(target: Target) -> f64 {
    match target {
        Target::P720 => 720.0 * 1280.0 / 1_000_000.0,
        Target::P1080 => 1080.0 * 1920.0 / 1_000_000.0,
        Target::K2 => 1440.0 * 2560.0 / 1_000_000.0,
        Target::K4 => 2160.0 * 3840.0 / 1_000_000.0,
    }
}

fn extract_video_url(v: &Value) -> Option<String> {
    v.get("video")
        .and_then(|v| v.get("url"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
        .or_else(|| v.get("url").and_then(Value::as_str).map(ToOwned::to_owned))
}

fn result_duration_seconds(v: &Value) -> Option<f64> {
    v.get("duration").and_then(Value::as_f64)
}

fn local_duration_seconds(input: &str) -> Option<f64> {
    if is_url(input) || !Path::new(input).is_file() {
        return None;
    }
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
            input,
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout).ok()?.trim().parse().ok()
}

fn read_secret(name: &str) -> Result<String> {
    if let Ok(v) = env::var(name) {
        if !v.trim().is_empty() {
            return Ok(v.trim().to_string());
        }
    }
    let p = format!("/run/secrets/{name}");
    if let Ok(v) = fs::read_to_string(&p) {
        if !v.trim().is_empty() {
            return Ok(v.trim().to_string());
        }
    }
    bail!("{name} missing; set ${name} or /run/secrets/{name}")
}

fn decode(res: reqwest::blocking::Response) -> Result<Value> {
    let status = res.status();
    let text = res.text()?;
    let parsed = serde_json::from_str::<Value>(&text).unwrap_or_else(|_| json!({"raw": text}));
    if !status.is_success() {
        bail!("http {status}: {parsed}");
    }
    Ok(parsed)
}

fn mime_for_path(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|v| v.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        _ => "application/octet-stream",
    }
}

fn is_url(input: &str) -> bool {
    input.starts_with("http://") || input.starts_with("https://")
}

fn print_json(value: &Value, pretty: bool) -> Result<()> {
    if pretty {
        println!("{}", serde_json::to_string_pretty(value)?);
    } else {
        println!("{}", serde_json::to_string(value)?);
    }
    Ok(())
}

fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

fn round6(value: f64) -> f64 {
    (value * 1_000_000.0).round() / 1_000_000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use httpmock::prelude::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    fn test_client(server: &MockServer) -> ApiClient {
        ApiClient {
            http: Client::builder().build().unwrap(),
            fal_key: "test-key".into(),
            queue_url: server.base_url(),
            rest_url: server.base_url(),
            cdn_url: server.base_url(),
            cdn_fallback_url: server.base_url(),
        }
    }

    #[test]
    fn bytedance_payload_uses_locked_defaults() {
        let args = VideoArgs {
            input: "https://example.com/in.mp4".into(),
            model: ModelKind::Bytedance,
            target: Target::P1080,
            fps: Fps::Fps30,
            bytedance_preset: BytedancePreset::Aigc,
            bytedance_tier: BytedanceTier::Standard,
            bytedance_fidelity: BytedanceFidelity::High,
            topaz_model: "Proteus".into(),
            out: Some("out.mp4".into()),
            no_wait: false,
            poll_interval_secs: 1,
            max_wait_secs: 5,
        };
        let body = payload_for(ModelKind::Bytedance, &args, "https://example.com/in.mp4").unwrap();
        assert_eq!(body["target_resolution"], "1080p");
        assert_eq!(body["target_fps"], "30fps");
        assert_eq!(body["enhancement_preset"], "aigc");
        assert_eq!(body["enhancement_tier"], "standard");
    }

    #[test]
    fn price_estimates_match_public_fal_rates() {
        assert_eq!(
            estimate_cost(ModelKind::Bytedance, Target::P1080, 15.0),
            Some(0.108)
        );
        assert_eq!(estimate_cost(ModelKind::Topaz, Target::K4, 15.0), Some(1.2));
        assert_eq!(
            estimate_cost(ModelKind::Flashvsr, Target::P1080, 10.0),
            Some(0.31104)
        );
    }

    #[test]
    fn extracts_video_urls() {
        assert_eq!(
            extract_video_url(&json!({"video": {"url": "https://x.test/o.mp4"}})).as_deref(),
            Some("https://x.test/o.mp4")
        );
    }

    #[test]
    fn local_file_uploads_then_downloads_result() {
        let server = MockServer::start();
        server.mock(|when, then| {
            when.method(POST)
                .path("/storage/auth/token")
                .query_param("storage_type", "fal-cdn-v3");
            then.status(200).json_body(json!({
                "token": "upload-token",
                "token_type": "Bearer",
                "base_url": server.base_url()
            }));
        });
        server.mock(|when, then| {
            when.method(POST)
                .path("/files/upload")
                .header("authorization", "Bearer upload-token");
            then.status(200)
                .json_body(json!({"access_url": "https://files.test/in.mp4"}));
        });
        server.mock(|when, then| {
            when.method(POST)
                .path(format!("/{}", ENDPOINT_BYTEDANCE))
                .json_body_partial(r#"{"video_url":"https://files.test/in.mp4"}"#);
            then.status(200).json_body(json!({
                "status": "IN_QUEUE",
                "request_id": "req-1",
                "status_url": format!("{}/{}/requests/req-1/status", server.base_url(), ENDPOINT_BYTEDANCE),
                "response_url": format!("{}/{}/requests/req-1", server.base_url(), ENDPOINT_BYTEDANCE)
            }));
        });
        server.mock(|when, then| {
            when.method(GET)
                .path(format!("/{}/requests/req-1/status", ENDPOINT_BYTEDANCE));
            then.status(200)
                .json_body(json!({"status": "COMPLETED", "request_id": "req-1"}));
        });
        server.mock(|when, then| {
            when.method(GET)
                .path(format!("/{}/requests/req-1", ENDPOINT_BYTEDANCE));
            then.status(200).json_body(json!({
                "duration": 10.0,
                "video": {"url": format!("{}/download.mp4", server.base_url())}
            }));
        });
        server.mock(|when, then| {
            when.method(GET).path("/download.mp4");
            then.status(200).body("fake video");
        });

        let mut file = NamedTempFile::with_suffix(".mp4").unwrap();
        file.write_all(b"fake input").unwrap();
        let out = NamedTempFile::new().unwrap().path().to_path_buf();
        let args = VideoArgs {
            input: file.path().to_string_lossy().to_string(),
            model: ModelKind::Bytedance,
            target: Target::P1080,
            fps: Fps::Fps30,
            bytedance_preset: BytedancePreset::Aigc,
            bytedance_tier: BytedanceTier::Standard,
            bytedance_fidelity: BytedanceFidelity::High,
            topaz_model: "Proteus".into(),
            out: Some(out.clone()),
            no_wait: false,
            poll_interval_secs: 1,
            max_wait_secs: 5,
        };
        let summary = run_video(&test_client(&server), &args, false).unwrap();
        assert_eq!(summary.request_id, "req-1");
        assert_eq!(summary.estimated_cost, Some(0.072));
        assert_eq!(fs::read_to_string(out).unwrap(), "fake video");
    }
}
