//! airec: メニューバー常駐の録音+文字起こし (システム音声 + マイク → Whisper → Markdown)
use std::{
    fs,
    io::Write,
    path::PathBuf,
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use chrono::{DateTime, Local, TimeDelta};
use screencapturekit::prelude::*;
use screencapturekit::stream::delegate_trait::ErrorHandler;
use tao::{
    event::{Event, StartCause},
    event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy},
    platform::macos::{ActivationPolicy, EventLoopExtMacOS},
};
use tray_icon::{
    TrayIconBuilder,
    menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu},
};
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

const SR: usize = 16000; // Whisper 入力サンプルレート
/// 設定メニューに出すパラメータ: (config キー, 表示名, 既定値, 選択肢)
const SETTINGS: [(&str, &str, f32, &[(f32, &str)]); 4] = [
    ("pause_sec", "区切りとみなす無音", 1.0, &[(0.5, "0.5秒"), (1.0, "1秒"), (1.5, "1.5秒"), (2.0, "2秒")]),
    ("min_sec", "最短区間 (短いほど日英の切替に強い)", 2.0, &[(2.0, "2秒"), (5.0, "5秒"), (10.0, "10秒")]),
    ("max_sec", "最長区間 (無音が無くても区切る)", 30.0, &[(15.0, "15秒"), (30.0, "30秒")]),
    ("silence_rms", "無音とみなす音量", 0.005, &[(0.002, "小 (静かな環境)"), (0.005, "標準"), (0.01, "大"), (0.02, "特大 (騒がしい環境)")]),
];
const PAUSE: usize = 0;
const MIN: usize = 1;
const MAX: usize = 2;
const SILENCE: usize = 3;
type Params = [f32; 4];
const SPEECH_RMS: f32 = 0.002; // これ未満のチャンクは認識しない(幻聴対策)
const MODEL_FILE: &str = "ggml-large-v3-turbo.bin";
const MODEL_URL: &str = "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo.bin";
const HALLUCINATIONS: &[&str] = &["ご視聴ありがとうございました", "ご視聴ありがとうございました。", "Thank you.", "Thanks for watching!"];

type Chunk = (DateTime<Local>, usize, Vec<f32>); // (開始時刻, 系統, 音声)
const SOURCES: [&str; 2] = ["🔊", "🎤"]; // 出力行の系統ラベル: スピーカー(システム音声) / マイク

enum UserEvent {
    Menu(MenuEvent),
    Title(&'static str),
}

struct Shared {
    bufs: Mutex<[Vec<f32>; 2]>, // [システム音声, マイク] 16kHz モノラル
    enabled: [AtomicBool; 2], // [スピーカー, マイク] の録音を有効にするか
    dead: AtomicBool, // ストリームがエラー停止した
    outdir: Mutex<PathBuf>,
    params: Mutex<Params>,
}

fn app_dir() -> PathBuf {
    dirs::data_dir().unwrap().join("airec")
}

// ---------------------------------------------------------------- 音声処理(純粋関数)
fn rms(a: &[f32]) -> f32 {
    if a.is_empty() { 0.0 } else { (a.iter().map(|x| x * x).sum::<f32>() / a.len() as f32).sqrt() }
}

/// 1 AudioBuffer 分の PCM バイト列 → f32
fn pcm_to_f32(b: &[u8], is_float: bool, bits: u32) -> Vec<f32> {
    match (is_float, bits) {
        (true, _) => b.chunks_exact(4).map(|c| f32::from_ne_bytes(c.try_into().unwrap())).collect(),
        (false, 16) => b.chunks_exact(2).map(|c| i16::from_ne_bytes(c.try_into().unwrap()) as f32 / 32768.0).collect(),
        _ => b.chunks_exact(4).map(|c| i32::from_ne_bytes(c.try_into().unwrap()) as f32 / 2147483648.0).collect(),
    }
}

/// (サンプル列, そのバッファ内のインターリーブチャネル数) の並び → モノラル 16kHz。planar はバッファがチャネルごとに分かれる
fn to_mono_16k(bufs: &[(Vec<f32>, usize)], rate: f64) -> Vec<f32> {
    let mono: Vec<Vec<f32>> = bufs
        .iter()
        .map(|(a, ch)| a.chunks_exact(*ch).map(|f| f.iter().sum::<f32>() / *ch as f32).collect())
        .collect();
    let n = mono.iter().map(Vec::len).min().unwrap_or(0);
    let a: Vec<f32> = (0..n).map(|i| mono.iter().map(|m| m[i]).sum::<f32>() / mono.len() as f32).collect();
    resample(&a, rate)
}

// ponytail: 線形補間リサンプル。音質が問題なら rubato 等へ
fn resample(a: &[f32], rate: f64) -> Vec<f32> {
    if rate as usize == SR || a.len() < 2 {
        return a.to_vec();
    }
    let n = (a.len() as f64 * SR as f64 / rate) as usize;
    let step = (a.len() - 1) as f64 / (n.max(2) - 1) as f64;
    (0..n)
        .map(|i| {
            let x = i as f64 * step;
            let (j, f) = (x as usize, x.fract() as f32);
            a[j] * (1.0 - f) + a[(j + 1).min(a.len() - 1)] * f
        })
        .collect()
}

/// 最短区間以降で最初の「区切りとみなす無音」の中央で区切る位置。無ければ None (最長区間超なら全体)
fn cut_point(a: &[f32], p: &Params) -> Option<usize> {
    let f = SR / 10; // 0.1秒フレーム
    let k = ((p[PAUSE] * 10.0).round() as usize).max(1);
    let quiet: Vec<bool> = a.chunks_exact(f).map(|c| rms(c) < p[SILENCE]).collect();
    ((p[MIN] * 10.0) as usize..(quiet.len() + 1).saturating_sub(k))
        .find(|&i| quiet[i..i + k].iter().all(|&q| q))
        .map(|i| (i + k / 2) * f)
        .or((a.len() as f32 >= p[MAX] * SR as f32).then_some(a.len()))
}

/// 系統 src (0=スピーカー, 1=マイク) のバッファから、区切れるなら先頭の区間を取り出す。残りはバッファに残る
fn take(sh: &Shared, src: usize, force: bool) -> Option<Chunk> {
    let mut b = sh.bufs.lock().unwrap();
    let v = &mut b[src];
    let n = v.len();
    let c = if n == 0 { None } else if force { Some(n) } else { cut_point(v, &sh.params.lock().unwrap()) }?;
    let mut a: Vec<f32> = v.drain(..c).collect();
    a.iter_mut().for_each(|x| *x = x.clamp(-1.0, 1.0));
    Some((Local::now() - TimeDelta::milliseconds((n * 1000 / SR) as i64), src, a))
}

// ---------------------------------------------------------------- 取り込み (ScreenCaptureKit)
fn decode(sb: &CMSampleBuffer) -> Option<Vec<f32>> {
    let fd = sb.format_description()?;
    let (rate, bits, float) = (fd.audio_sample_rate()?, fd.audio_bits_per_channel().unwrap_or(32), fd.audio_is_float());
    let abl = sb.audio_buffer_list().ok()?;
    let bufs: Vec<_> = abl.iter().map(|b| (pcm_to_f32(b.data(), float, bits), (b.number_channels as usize).max(1))).collect();
    Some(to_mono_16k(&bufs, rate))
}

fn start_stream(sh: &Arc<Shared>, want: [bool; 2]) -> Result<SCStream, String> {
    let e = |e: SCError| format!("{e:?}");
    let content = SCShareableContent::get().map_err(e)?;
    let display = content.displays().into_iter().next().ok_or("ディスプレイが見つかりません")?;
    let filter = SCContentFilter::create().with_display(&display).with_excluding_windows(&[]).build().map_err(e)?;
    let cfg = SCStreamConfiguration::new()
        .with_width(2) // 映像は最小限
        .with_height(2)
        .with_minimum_frame_interval(&CMTime::new(1, 1))
        .with_captures_audio(want[0])
        .with_excludes_current_process_audio(true)
        .with_sample_rate(48000)
        .with_channel_count(1)
        .with_captures_microphone(want[1])
        .map_err(e)?;
    let s = sh.clone();
    let mut stream = SCStream::new_with_delegate(
        &filter,
        &cfg,
        ErrorHandler::new(move |err: SCError| {
            eprintln!("stream stopped: {err:?}");
            s.dead.store(true, SeqCst);
        }),
    )
    .map_err(e)?;
    for (i, ty) in [SCStreamOutputType::Audio, SCStreamOutputType::Microphone].into_iter().enumerate() {
        if !want[i] {
            continue;
        }
        let s = sh.clone();
        stream
            .add_output_handler(
                move |sb: CMSampleBuffer, _| {
                    if let Some(a) = decode(&sb) {
                        s.bufs.lock().unwrap()[i].extend(a);
                    }
                },
                ty,
            )
            .map_err(e)?;
    }
    stream.add_output_handler(|_: CMSampleBuffer, _| {}, SCStreamOutputType::Screen).map_err(e)?; // 映像は捨てる
    stream.start_capture().map_err(e)?;
    Ok(stream)
}

/// 0.5秒ごとに区切りを探して認識へ回す。ストリームの開始・停止・自動再接続(ディスプレイのスリープ等)もここ
fn supervisor(sh: Arc<Shared>, tx: mpsc::Sender<Chunk>, ui: EventLoopProxy<UserEvent>) {
    let mut stream: Option<SCStream> = None;
    let mut active = [false; 2]; // 動いているストリームの構成
    let mut prev = [false; 2];
    let mut retry_at = Instant::now();
    loop {
        thread::sleep(Duration::from_millis(500));
        if sh.dead.swap(false, SeqCst) {
            stream = None;
            retry_at = Instant::now() + Duration::from_secs(5);
        }
        let want = wanted(&sh);
        if want != prev {
            // 有効な系統が変わった → 作り直す(無効にしたマイクは開かない)
            if let Some(s) = stream.take() {
                let _ = s.stop_capture();
            }
            retry_at = Instant::now();
            let _ = ui.send_event(UserEvent::Title(icon(want)));
        }
        prev = want;
        if want != [false; 2] && (stream.is_none() || active != want) && Instant::now() >= retry_at {
            match start_stream(&sh, want) {
                Ok(s) => {
                    stream = Some(s);
                    active = want;
                    let _ = ui.send_event(UserEvent::Title(icon(want)));
                }
                Err(err) => {
                    eprintln!("airec: 録音を開始できません(画面収録の権限を確認): {err}");
                    let _ = ui.send_event(UserEvent::Title("⚠️"));
                    retry_at = Instant::now() + Duration::from_secs(5);
                }
            }
        }
        for src in 0..2 {
            while let Some(c) = take(&sh, src, !want[src]) {
                let _ = tx.send(c);
            }
        }
    }
}

fn wanted(sh: &Shared) -> [bool; 2] {
    [sh.enabled[0].load(SeqCst), sh.enabled[1].load(SeqCst)]
}

/// メニューバーの表示: 両方 🎙 / スピーカーのみ 🔊 / マイクのみ 🎤 / 停止 ⏸
fn icon(w: [bool; 2]) -> &'static str {
    match w {
        [true, true] => "🎙",
        [true, false] => SOURCES[0],
        [false, true] => SOURCES[1],
        _ => "⏸",
    }
}

// ---------------------------------------------------------------- 認識・出力
fn transcriber(sh: Arc<Shared>, rx: mpsc::Receiver<Chunk>, ui: EventLoopProxy<UserEvent>) {
    let model = app_dir().join(MODEL_FILE);
    if !model.exists() {
        let _ = ui.send_event(UserEvent::Title("⏬"));
        let part = model.with_extension("part");
        let ok = Command::new("curl").args(["-fL", "--retry", "3", "-o"]).arg(&part).arg(MODEL_URL).status().is_ok_and(|s| s.success());
        if !ok || fs::rename(&part, &model).is_err() {
            eprintln!("airec: モデルのダウンロードに失敗: {MODEL_URL}");
            let _ = ui.send_event(UserEvent::Title("⚠️"));
            return;
        }
        let _ = ui.send_event(UserEvent::Title(icon(wanted(&sh))));
    }
    whisper_rs::install_logging_hooks(); // whisper.cpp のログを黙らせる
    let ctx = WhisperContext::new_with_params(model.to_str().unwrap(), WhisperContextParameters::default()).expect("モデル読み込み失敗");
    let mut state = ctx.create_state().expect("whisper state");
    for (start, src, mut audio) in rx {
        if rms(&audio) < SPEECH_RMS {
            continue;
        }
        audio.resize(audio.len().max(SR * 11 / 10), 0.0); // whisper.cpp は 1 秒未満を受け付けない
        let mut p = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        p.set_language(Some("auto"));
        p.set_no_context(true);
        p.set_print_special(false);
        p.set_print_progress(false);
        p.set_print_realtime(false);
        p.set_print_timestamps(false);
        if let Err(err) = state.full(p, &audio) {
            eprintln!("whisper: {err:?}");
            continue;
        }
        // 区間(無音で区切った発話のまとまり)ごとに1行。日本語等は詰めて、英語等は空白で連結
        let sep = if matches!(whisper_rs::get_lang_str(state.full_lang_id_from_state()), Some("ja" | "zh" | "ko")) { "" } else { " " };
        let mut t0 = None;
        let texts: Vec<String> = state
            .as_iter()
            .filter_map(|s| {
                let t = s.to_str_lossy().ok()?.trim().to_string();
                let keep = s.no_speech_probability() < 0.6 && !t.is_empty() && !HALLUCINATIONS.contains(&t.as_str());
                keep.then(|| {
                    t0.get_or_insert(s.start_timestamp());
                    t
                })
            })
            .collect();
        let Some(t0) = t0 else { continue };
        let lines = [format!("[{}] {} {}", (start + TimeDelta::milliseconds(t0 * 10)).format("%H:%M:%S"), SOURCES[src], texts.join(sep))];
        let out = sh.outdir.lock().unwrap().clone();
        let r = fs::create_dir_all(&out).and_then(|_| {
            let f = out.join(format!("{}.md", start.format("%Y-%m-%d")));
            writeln!(fs::OpenOptions::new().create(true).append(true).open(f)?, "{}", lines.join("\n"))
        });
        if let Err(err) = r {
            eprintln!("airec: 書き込み失敗 {}: {err}", out.display());
        }
    }
}

// ---------------------------------------------------------------- メニューバー
fn save_conf(sh: &Shared) {
    let p = *sh.params.lock().unwrap();
    let params: serde_json::Map<_, _> = SETTINGS.iter().zip(p).map(|(s, v)| (s.0.to_string(), v.into())).collect();
    let c = serde_json::json!({"speaker": sh.enabled[0].load(SeqCst), "mic": sh.enabled[1].load(SeqCst), "outdir": *sh.outdir.lock().unwrap(), "params": params});
    let _ = fs::create_dir_all(app_dir()).and_then(|_| fs::write(app_dir().join("config.json"), c.to_string()));
}

fn main() {
    let conf: serde_json::Value = fs::read(app_dir().join("config.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let sh = Arc::new(Shared {
        bufs: Mutex::default(),
        enabled: ["speaker", "mic"].map(|k| AtomicBool::new(conf[k].as_bool().or(conf["enabled"].as_bool()).unwrap_or(true))),
        dead: AtomicBool::new(false),
        outdir: Mutex::new(conf["outdir"].as_str().map(PathBuf::from).unwrap_or_else(|| dirs::document_dir().unwrap().join("airec"))),
        params: Mutex::new(SETTINGS.map(|(k, _, d, _)| conf["params"][k].as_f64().map_or(d, |v| v as f32))),
    });

    let mut el = EventLoopBuilder::<UserEvent>::with_user_event().build();
    el.set_activation_policy(ActivationPolicy::Accessory); // Dock に出さない
    let p = el.create_proxy();
    MenuEvent::set_event_handler(Some(Arc::new(move |e| {
        let _ = p.send_event(UserEvent::Menu(e));
    })));
    let (tx, rx) = mpsc::channel();
    let (s, p) = (sh.clone(), el.create_proxy());
    thread::spawn(move || transcriber(s, rx, p));
    let (s, p) = (sh.clone(), el.create_proxy());
    thread::spawn(move || supervisor(s, tx, p));

    let folder_label = |sh: &Shared| format!("📂 {}", sh.outdir.lock().unwrap().display());
    let toggles = ["スピーカーの録音を有効", "マイクの録音を有効"].map(|l| CheckMenuItem::new(l, true, false, None));
    toggles.iter().zip(wanted(&sh)).for_each(|(t, on)| t.set_checked(on));
    let folder = MenuItem::new(folder_label(&sh), true, None);
    let choose = MenuItem::new("出力フォルダを変更…", true, None);
    let quit = MenuItem::new("終了", true, None);
    // 設定: パラメータごとのサブメニューに選択肢をチェック項目で並べる (id = "s<param>:<choice>")
    let settings = Submenu::new("設定", true);
    settings.append_items(&[&choose, &PredefinedMenuItem::separator()]).unwrap();
    let choices: Vec<Vec<CheckMenuItem>> = SETTINGS
        .iter()
        .enumerate()
        .map(|(i, (_, label, _, opts))| {
            let cur = sh.params.lock().unwrap()[i];
            let sub = Submenu::new(*label, true);
            let items: Vec<_> = opts.iter().enumerate().map(|(j, (v, l))| CheckMenuItem::with_id(format!("s{i}:{j}"), *l, true, *v == cur, None)).collect();
            items.iter().for_each(|it| sub.append(it).unwrap());
            settings.append(&sub).unwrap();
            items
        })
        .collect();
    let mut tray = None;

    el.run(move |event, _, flow| {
        *flow = ControlFlow::Wait;
        match event {
            Event::NewEvents(StartCause::Init) => {
                let menu = Menu::new();
                let sep = PredefinedMenuItem::separator();
                menu.append_items(&[&toggles[0], &toggles[1], &sep, &folder, &settings, &PredefinedMenuItem::separator(), &quit]).unwrap();
                tray = Some(TrayIconBuilder::new().with_title(icon(wanted(&sh))).with_menu(Box::new(menu)).build().unwrap());
            }
            Event::UserEvent(UserEvent::Title(t)) => {
                if let Some(tr) = &tray {
                    tr.set_title(Some(t));
                }
            }
            Event::UserEvent(UserEvent::Menu(e)) => {
                if let Some(i) = toggles.iter().position(|t| e.id == *t.id()) {
                    let on = !sh.enabled[i].load(SeqCst);
                    sh.enabled[i].store(on, SeqCst);
                    toggles[i].set_checked(on);
                    save_conf(&sh);
                } else if e.id == *folder.id() {
                    let d = sh.outdir.lock().unwrap().clone();
                    let _ = fs::create_dir_all(&d);
                    let _ = Command::new("open").arg(d).status();
                } else if e.id == *choose.id() {
                    if let Some(d) = rfd::FileDialog::new().set_can_create_directories(true).pick_folder() {
                        *sh.outdir.lock().unwrap() = d;
                        folder.set_text(folder_label(&sh));
                        save_conf(&sh);
                    }
                } else if let Some((i, j)) = e.id.0.strip_prefix('s').and_then(|r| r.split_once(':')) {
                    let (i, j): (usize, usize) = (i.parse().unwrap(), j.parse().unwrap());
                    sh.params.lock().unwrap()[i] = SETTINGS[i].3[j].0;
                    choices[i].iter().enumerate().for_each(|(k, it)| it.set_checked(k == j));
                    save_conf(&sh);
                } else if e.id == *quit.id() {
                    // 通常終了だと whisper.cpp(Metal) の静的デストラクタが assert で落ちるため即終了する
                    unsafe { libc::_exit(0) };
                }
            }
            _ => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_conversion() {
        let a = to_mono_16k(&[([0.5f32, -0.5].repeat(8000), 2)], 16000.0); // interleaved L/R
        assert!(a.len() == 8000 && a.iter().all(|x| x.abs() < 1e-6));
        let a = to_mono_16k(&[(vec![1.0; 100], 1), (vec![0.0; 100], 1)], 16000.0); // planar
        assert!(a.len() == 100 && (a[0] - 0.5).abs() < 1e-6);
        let a = resample(&pcm_to_f32(&[16384i16.to_ne_bytes(); 48000].concat(), false, 16), 48000.0);
        assert!(a.len() == 16000 && (a[0] - 0.5).abs() < 1e-6);
    }

    #[test]
    fn cutting() {
        let p: Params = SETTINGS.map(|s| s.2); // 既定値: 無音1秒, 最短2秒, 最長30秒
        let (z, v) = (vec![0.0f32; SR], vec![0.1f32; SR]); // 1秒の無音 / 有音
        let f = SR / 10;
        assert_eq!(cut_point(&[&v[..], &v, &v, &z, &v].concat(), &p), Some((30 + 5) * f)); // 無音1秒の中央
        assert_eq!(cut_point(&[&z[..], &v, &v].concat(), &p), None); // 最短区間前の無音では切らない
        assert_eq!(cut_point(&v.repeat(10), &p), None);
        assert_eq!(cut_point(&v.repeat(30), &p), Some(30 * SR));
        let mut q = p;
        q[PAUSE] = 2.0; // 無音1秒では切らない
        assert_eq!(cut_point(&[&v[..], &v, &v, &z, &v].concat(), &q), None);
        // 設定の選択肢に既定値が含まれている(メニューにチェックが付く)
        assert!(SETTINGS.iter().all(|(_, _, d, o)| o.iter().any(|(v, _)| v == d)));
    }
}
