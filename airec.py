"""airec: メニューバー常駐の録音+文字起こし (システム音声 + マイク → Whisper → Markdown)"""
import json, queue, sys, threading, time
from datetime import datetime
from pathlib import Path

import numpy as np

SR = 16000                      # Whisper 入力サンプルレート
MIN_SEC, MAX_SEC = 2, 30         # この範囲で無音箇所を探して区切る(短めに切ると日英混在でも区間ごとに言語判定が効く)
PAUSE_SEC = 1.0                 # これ以上の無音を区切りとみなす
SILENCE_RMS = 0.005             # 無音判定(区切り用)。環境に合わせて調整
SPEECH_RMS = 0.002              # これ未満のチャンクは認識しない(幻聴対策)
MODEL = "mlx-community/whisper-large-v3-turbo"
HALLUCINATIONS = {"ご視聴ありがとうございました", "ご視聴ありがとうございました。", "Thank you.", "Thanks for watching!"}
CONF = Path.home() / "Library/Application Support/airec/config.json"


def to_mono_16k(raw: bytes, rate: float, ch: int, is_float: bool, bits: int, planar: bool) -> np.ndarray:
    """CoreAudio の PCM バイト列 → float32 モノラル 16kHz"""
    a = np.frombuffer(raw, np.float32 if is_float else {16: np.int16, 32: np.int32}[bits]).astype(np.float32)
    if not is_float:
        a /= float(2 ** (bits - 1))
    if ch > 1:
        a = a.reshape(ch, -1).mean(0) if planar else a.reshape(-1, ch).mean(1)
    if rate != SR:  # ponytail: 線形補間リサンプル。音質が問題なら soxr 等へ
        n = int(len(a) * SR / rate)
        a = np.interp(np.linspace(0, len(a) - 1, n), np.arange(len(a)), a).astype(np.float32)
    return a


def cut_point(a: np.ndarray):
    """MIN_SEC 以降で最初の PAUSE_SEC 無音の中央で区切る位置。無ければ None (MAX_SEC 超なら全体)"""
    f = SR // 10                                          # 0.1秒フレーム
    n, k = len(a) // f, int(PAUSE_SEC * 10)
    quiet = np.sqrt((a[:n * f].reshape(n, f) ** 2).mean(1)) < SILENCE_RMS
    for i in range(MIN_SEC * 10, n - k + 1):
        if quiet[i:i + k].all():
            return (i + k // 2) * f
    return len(a) if len(a) >= MAX_SEC * SR else None


def rms(a):
    return float(np.sqrt(np.mean(a * a))) if len(a) else 0.0


# ---------------------------------------------------------------- 認識・出力
class Transcriber(threading.Thread):
    def __init__(self, get_outdir):
        super().__init__(daemon=True)
        self.q, self.get_outdir = queue.Queue(), get_outdir

    def run(self):
        import mlx_whisper
        mlx_whisper.transcribe(np.zeros(SR, np.float32), path_or_hf_repo=MODEL)  # 初回にモデルDL・ロード
        while True:
            start, audio = self.q.get()
            if rms(audio) < SPEECH_RMS:
                continue
            r = mlx_whisper.transcribe(audio, path_or_hf_repo=MODEL, language=None,
                                       condition_on_previous_text=False)
            lines = [f"[{datetime.fromtimestamp(start + s['start']):%H:%M:%S}] {s['text'].strip()}"
                     for s in r["segments"]
                     if s["no_speech_prob"] < 0.6 and s["text"].strip() not in HALLUCINATIONS and s["text"].strip()]
            if lines:
                out = Path(self.get_outdir()); out.mkdir(parents=True, exist_ok=True)
                with open(out / f"{datetime.fromtimestamp(start):%Y-%m-%d}.md", "a", encoding="utf-8") as f:
                    f.write("\n".join(lines) + "\n")


# ---------------------------------------------------------------- 取り込み (ScreenCaptureKit)
import objc
import CoreMedia as CM
import ScreenCaptureKit as SCK
# PyObjC の遅延ロードはスレッド競合で KeyError になるので、コールバックで使う関数を先に解決しておく
for _f in ("CMSampleBufferIsValid", "CMAudioFormatDescriptionGetStreamBasicDescription", "CMSampleBufferGetFormatDescription",
           "CMSampleBufferGetDataBuffer", "CMBlockBufferCopyDataBytes", "CMBlockBufferGetDataLength"):
    getattr(CM, _f)
from Foundation import NSObject


class Capture(NSObject, protocols=[objc.protocolNamed("SCStreamOutput"), objc.protocolNamed("SCStreamDelegate")]):
    def initWithSink_(self, sink):
        self = objc.super(Capture, self).init()
        self.sink, self.stream, self.lock = sink, None, threading.Lock()
        self.bufs = {SCK.SCStreamOutputTypeAudio: [], SCK.SCStreamOutputTypeMicrophone: []}
        self.running = False
        threading.Thread(target=self._segmenter, daemon=True).start()
        return self

    @objc.python_method
    def start(self, on_error):
        self.on_error = on_error
        def got(content, err):
            if err or not content.displays():
                if self.running:  # 再接続中(ディスプレイ未復帰)はリトライし続ける
                    return threading.Timer(5, lambda: self.running and self.start(on_error)).start()
                return on_error(f"画面収録の権限を確認してください: {err}")
            cfg = SCK.SCStreamConfiguration.alloc().init()
            cfg.setCapturesAudio_(True); cfg.setCaptureMicrophone_(True)
            cfg.setExcludesCurrentProcessAudio_(True)
            cfg.setSampleRate_(48000); cfg.setChannelCount_(1)
            cfg.setWidth_(2); cfg.setHeight_(2); cfg.setMinimumFrameInterval_(CM.CMTimeMake(1, 1))  # 映像は最小限
            flt = SCK.SCContentFilter.alloc().initWithDisplay_excludingWindows_(content.displays()[0], [])
            self.stream = SCK.SCStream.alloc().initWithFilter_configuration_delegate_(flt, cfg, self)
            for t in (SCK.SCStreamOutputTypeScreen, SCK.SCStreamOutputTypeAudio, SCK.SCStreamOutputTypeMicrophone):
                self.stream.addStreamOutput_type_sampleHandlerQueue_error_(self, t, None, None)
            self.stream.startCaptureWithCompletionHandler_(lambda e: e and on_error(f"開始失敗: {e}"))
            self.running = True
        SCK.SCShareableContent.getShareableContentWithCompletionHandler_(got)

    @objc.python_method
    def stop(self):
        self.running = False
        if self.stream:
            self.stream.stopCaptureWithCompletionHandler_(None); self.stream = None
        self._flush()

    # SCStreamOutput
    def stream_didOutputSampleBuffer_ofType_(self, stream, sbuf, kind):
        if kind not in self.bufs or not CM.CMSampleBufferIsValid(sbuf):
            return
        d = CM.CMAudioFormatDescriptionGetStreamBasicDescription(CM.CMSampleBufferGetFormatDescription(sbuf))
        bb = CM.CMSampleBufferGetDataBuffer(sbuf)
        if d is None or bb is None:
            return
        _, raw = CM.CMBlockBufferCopyDataBytes(bb, 0, CM.CMBlockBufferGetDataLength(bb), None)
        rate, _, flags, _, _, _, ch, bits, _ = d  # AudioStreamBasicDescription はタプルで返る
        a = to_mono_16k(bytes(raw), rate, ch, bool(flags & 1), bits, bool(flags & 32))
        with self.lock:
            self.bufs[kind].append(a)

    # SCStreamDelegate
    def stream_didStopWithError_(self, stream, err):
        print("stream stopped:", err, file=sys.stderr)
        self.stream = None
        if self.running:  # ディスプレイのスリープ・切替等で止まる → 少し待って取り直す
            threading.Timer(5, lambda: self.running and self.start(self.on_error)).start()

    @objc.python_method
    def _take(self, force):
        with self.lock:
            sys_a, mic_a = (np.concatenate(v) if v else np.zeros(0, np.float32) for v in self.bufs.values())
            n = max(len(sys_a), len(mic_a))
            # ponytail: 2系統を単純加算。到着ズレ数十ms程度は認識に影響しない。話者を分けたくなったら別々に認識
            mix = np.zeros(n, np.float32); mix[:len(sys_a)] += sys_a; mix[:len(mic_a)] += mic_a
            c = n if force else cut_point(mix)
            if not n or c is None:
                return
            for v, a in zip(self.bufs.values(), (sys_a, mic_a)):  # 区切り以降は次の区間へ残す
                v[:] = [a[c:]] if len(a) > c else []
        self.sink.put((time.time() - n / SR, np.clip(mix[:c], -1, 1)))

    @objc.python_method
    def _flush(self):
        self._take(force=True)

    @objc.python_method
    def _segmenter(self):
        while True:
            time.sleep(0.5)
            if self.running:
                self._take(force=False)


# ---------------------------------------------------------------- メニューバー
import rumps
from AppKit import NSOpenPanel, NSWorkspace, NSURL


class App(rumps.App):
    def __init__(self):
        super().__init__("airec", title="🎙", quit_button="終了")
        self.conf = {"enabled": True, "outdir": str(Path.home() / "Documents/airec")}
        if CONF.exists():
            self.conf |= json.loads(CONF.read_text())
        self.tr = Transcriber(lambda: self.conf["outdir"]); self.tr.start()
        self.cap = Capture.alloc().initWithSink_(self.tr.q)
        self.toggle = rumps.MenuItem("録音を有効にする", callback=self.on_toggle)
        self.folder = rumps.MenuItem("", callback=self.on_open)
        self.menu = [self.toggle, None, self.folder, rumps.MenuItem("出力フォルダを変更…", callback=self.on_choose), None]
        self.apply()

    def save(self):
        CONF.parent.mkdir(parents=True, exist_ok=True); CONF.write_text(json.dumps(self.conf, ensure_ascii=False))

    def apply(self):
        on = self.conf["enabled"]
        self.toggle.state, self.title = on, ("🎙" if on else "⏸")
        self.folder.title = f"📂 {self.conf['outdir']}"
        (self.cap.start(self.on_error) if on else self.cap.stop())

    def on_error(self, msg):
        print("airec:", msg, file=sys.stderr)
        try:
            rumps.notification("airec", "録音できません", msg)
        except RuntimeError:  # .app 化していないと Info.plist が無く通知不可
            pass

    def on_toggle(self, _):
        self.conf["enabled"] = not self.conf["enabled"]; self.save(); self.apply()

    def on_open(self, _):
        Path(self.conf["outdir"]).mkdir(parents=True, exist_ok=True)
        NSWorkspace.sharedWorkspace().openURL_(NSURL.fileURLWithPath_(self.conf["outdir"]))

    def on_choose(self, _):
        p = NSOpenPanel.openPanel(); p.setCanChooseFiles_(False); p.setCanChooseDirectories_(True)
        p.setCanCreateDirectories_(True)
        if p.runModal() == 1:
            self.conf["outdir"] = p.URL().path(); self.save(); self.folder.title = f"📂 {self.conf['outdir']}"


def selftest():
    s = np.array([0.5, -0.5] * 8000, np.float32)
    a = to_mono_16k(s.tobytes(), 16000, 2, True, 32, False)            # interleaved L=0.5,R=-0.5
    assert len(a) == 8000 and abs(a).max() < 1e-6
    a = to_mono_16k((np.ones(48000, np.int16) * 16384).tobytes(), 48000, 1, False, 16, False)
    assert len(a) == 16000 and abs(a[0] - 0.5) < 1e-6
    a = to_mono_16k(np.r_[np.ones(100), np.zeros(100)].astype(np.float32).tobytes(), 16000, 2, True, 32, True)
    assert len(a) == 100 and abs(a[0] - 0.5) < 1e-6                  # planar
    z, v = np.zeros(SR, np.float32), np.full(SR, 0.1, np.float32)   # 1秒の無音 / 有音
    assert cut_point(np.r_[v, v, v, z, v]) == int((3 + PAUSE_SEC / 2) * SR) // (SR // 10) * (SR // 10)
    assert cut_point(np.r_[z, v, v]) is None                         # MIN_SEC 前の無音では切らない
    assert cut_point(np.tile(v, 10)) is None and cut_point(np.tile(v, 30)) == 30 * SR
    print("ok")


if __name__ == "__main__":
    if "--selftest" in sys.argv:
        selftest()
    else:
        from Foundation import NSBundle
        NSBundle.mainBundle().infoDictionary()["LSUIElement"] = "1"  # Dock に出さない
        App().run()
