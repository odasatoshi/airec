# airec

Mac で再生している音（スピーカー出力）とマイク入力を録音し、文字起こしして日付ごとの Markdown ファイルに追記する、メニューバー常駐アプリです。
日本語と英語が混在する会議を想定しており、発話の区間ごとに言語を自動判定します。

音声認識はローカルの [whisper.cpp](https://github.com/ggml-org/whisper.cpp)（Metal による GPU 実行）で行います。
録音した音声や文字起こし結果を外部へ送信することはありません。

## 特徴

- **2 系統の録音**：スピーカー出力とマイク入力を別々に取り込み、別々に文字起こしします。出力の各行には、どちらの音かを示すラベル（🔊 / 🎤）が付きます。
- **系統ごとの有効化**：スピーカーとマイクの録音を、メニューからそれぞれ有効または無効にできます。マイクを無効にするとマイク自体を開きません。
- **日英の自動判定**：無音で区切った区間ごとに言語を判定するため、日本語と英語が交互に話されても、それぞれの言語のまま書き起こします。
- **単一の実行ファイル**：Rust で書かれており、実行ファイルが依存するのは macOS 標準のライブラリだけです。

## 動作環境

- Apple Silicon の Mac
- macOS 15 以降（ScreenCaptureKit によるマイク取り込みに必要）
- 空きディスク容量 約 2 GB（音声認識モデル 約 1.6 GB を含む）

## インストール

[Releases](https://github.com/odasatoshi/airec/releases) から `airec-<バージョン>-macos-arm64.zip` をダウンロードして展開し、`airec.app` を「アプリケーション」フォルダに移動します。

配布している `airec.app` は、Apple の Developer ID による署名と公証を受けていません。
そのため初回の起動時に、macOS が「開発元を検証できない」として起動を止めます。
次のどちらかの方法で、起動を許可してください。

- **システム設定から許可する**：一度 `airec.app` を開こうとしてから、「システム設定 > プライバシーとセキュリティ」を開き、下部に表示される airec の「このまま開く」を押します。
- **ターミナルから許可する**：ダウンロード時に付いた隔離属性を外します。

  ```sh
  xattr -dr com.apple.quarantine /Applications/airec.app
  ```

いずれの方法も、配布元を信頼できる場合に限って行ってください。
気になる場合は、次節の手順でソースからビルドできます。
自分でビルドしたアプリには隔離属性が付かないため、この手順は不要です。

## ビルド

ビルドには次のものが必要です。

- [Rust](https://www.rust-lang.org/tools/install)（edition 2024 に対応するもの）
- CMake（`brew install cmake`）
- Xcode Command Line Tools（`xcode-select --install`）

```sh
git clone <このリポジトリ>
cd airec
./bundle.sh
```

`bundle.sh` はリリースビルドを行い、`airec.app` を作成して署名します。
初回のビルドは whisper.cpp のコンパイルを含むため、数分かかります。

### 署名用の証明書（推奨）

macOS は画面収録とマイクの権限を、アプリの署名に結び付けて記録します。
ad-hoc 署名（証明書なし）のままだと再ビルドのたびに別のアプリとして扱われ、権限の許可をやり直すことになります。

これを避けるには、コード署名用の自己署名証明書「airec local signing」をログインキーチェーンに一度作っておきます。
`bundle.sh` はこの名前の証明書があればそれで署名し、無ければ ad-hoc 署名にします。

```sh
openssl req -x509 -newkey rsa:2048 -keyout key.pem -out cert.pem -days 3650 -nodes \
  -subj "/CN=airec local signing" \
  -addext "extendedKeyUsage=critical,codeSigning" \
  -addext "keyUsage=critical,digitalSignature" \
  -addext "basicConstraints=critical,CA:false"
openssl pkcs12 -export -legacy -inkey key.pem -in cert.pem -out cert.p12 -passout pass:airec
security import cert.p12 -k ~/Library/Keychains/login.keychain-db -P airec -T /usr/bin/codesign
rm key.pem cert.pem cert.p12
```

証明書は信頼済みにする必要はありません。
`security find-identity -p codesigning` で「airec local signing」が表示されれば準備完了です。

## 初回起動

`airec.app` を開きます。

1. メニューバーに 🎙 が表示されます。Dock には表示されません。
2. 音声認識モデル（`ggml-large-v3-turbo.bin`、約 1.6 GB）を Hugging Face から自動でダウンロードします。ダウンロード中はメニューバーが ⏬ になります。
3. 「システム設定 > プライバシーとセキュリティ > 画面収録とシステムオーディオ録音」で airec を許可します。許可するまでメニューバーは ⚠️ のままで、5 秒ごとに再試行します。
4. マイクの許可を求めるダイアログが出たら許可します。

ログイン時に自動で起動したい場合は、「システム設定 > 一般 > ログイン項目」に `airec.app` を追加します。

## 使い方

メニューバーのアイコンをクリックすると、次のメニューが開きます。

```
☑ スピーカーの録音を有効
☑ マイクの録音を有効
──────
📂 ~/Documents/airec        ← クリックで出力フォルダを開く
設定 ▸
──────
終了
```

メニューバーのアイコンは、録音の状態を表します。

| 表示 | 状態 |
|---|---|
| 🎙 | スピーカーとマイクの両方を録音中 |
| 🔊 | スピーカーのみ録音中 |
| 🎤 | マイクのみ録音中 |
| ⏸ | 録音停止中 |
| ⏬ | 音声認識モデルをダウンロード中 |
| ⚠️ | 録音を開始できない（権限が無い、ディスプレイが見つからない、など） |

### 出力

文字起こし結果は、出力フォルダ（既定は `~/Documents/airec`）に `YYYY-MM-DD.md` の名前で日付ごとに追記されます。
無音で区切った区間ごとに 1 行です。

```
[10:15:02] 🔊 次のスライドでOMOPの語彙マッピングを説明します
[10:15:09] 🎤 すみません、その変換ルールは誰が管理していますか
[10:15:15] 🔊 Next, let's review the vocabulary mapping.
```

2 系統は別々に区切って認識するため、ファイル内での行の順序が時刻の順序と前後することがあります。
各行の時刻は、その区間の発話開始時刻です。

### 設定

「設定」サブメニューで、出力フォルダと音声の区切り方を変更できます。
変更はすぐに反映され、次回の起動時にも引き継がれます。

| 項目 | 選択肢 | 既定値 | 説明 |
|---|---|---|---|
| 出力フォルダを変更… | | `~/Documents/airec` | 文字起こし結果を保存するフォルダ |
| 区切りとみなす無音 | 0.5 / 1 / 1.5 / 2 秒 | 1 秒 | この長さ以上の無音で区間を区切ります。長くすると 1 行が長くなります |
| 最短区間 | 2 / 5 / 10 秒 | 2 秒 | これより短い区間は作りません。短いほど、日英の切り替えを区間ごとに判定しやすくなります |
| 最長区間 | 15 / 30 秒 | 30 秒 | 無音が無くても、この長さで区切ります |
| 無音とみなす音量 | 小 / 標準 / 大 / 特大 | 標準 | 騒がしい環境で区間が区切られない場合は大きくします |

## 注意事項

### 会議ツールとの併用

Teams や Zoom などの会議ツールと同時に使えます。
会議の相手の声はスピーカー出力として、自分の声はマイク入力として記録されます。
ただし、次の点に注意してください。

- **会議ツールでミュートしていても、マイクの録音は続きます。** airec は会議ツールを経由せずにマイクを直接録音するためです。記録したくない場合は「マイクの録音を有効」をオフにしてください。
- スピーカーで音を聞いていると、相手の声がマイクにも入り、🔊 と 🎤 の両方に記録されます。ヘッドホンやイヤホンを使うと避けられます。
- マイクは macOS のシステム設定で選択されている入力デバイスを使います。会議ツール側で別のマイクを選んでいる場合、airec とは異なるマイクになります。

### 録音の同意

会議や通話を録音、記録する際は、参加者への周知や同意の取得など、所属組織の規程と適用される法令に従ってください。

### データの保存場所

| データ | 場所 |
|---|---|
| 文字起こし結果 | 出力フォルダ（既定は `~/Documents/airec`） |
| 設定 | `~/Library/Application Support/airec/config.json` |
| 音声認識モデル | `~/Library/Application Support/airec/ggml-large-v3-turbo.bin` |

録音した音声そのものはファイルに保存しません。
文字起こしが終わった音声はメモリから破棄されます。

### 既知の制限

- 「終了」を選ぶと、文字起こし待ちの音声（最大で最長区間の長さ分）は破棄されます。
- 専門用語や固有名詞は誤認識されることがあります（例：「OMOP」が「AMET」になる）。
- 音声がほとんど無い区間では、Whisper が実際には話されていない定型句（「ご視聴ありがとうございました」など）を出力することがあります。代表的なものは除外していますが、すべては除外できません。

## 開発

```sh
cargo test --release   # 単体テスト（音声変換と区間の区切り）
./bundle.sh            # airec.app の作成
```

### 構成

| ファイル | 内容 |
|---|---|
| `src/main.rs` | アプリ本体（取り込み、区切り、文字起こし、メニュー） |
| `bundle.sh` | `airec.app` の作成と署名 |
| `.cargo/config.toml` | 最低動作環境（macOS 15）と、Swift ランタイムの検索パス |
| `.githooks/pre-commit` | 秘密情報、個人情報、巨大ファイルのコミットを防ぐフック |

処理は次の 3 つのスレッドで分担しています。

- **監視スレッド**：0.5 秒ごとに各系統のバッファから区切れる区間を取り出し、認識スレッドへ渡します。ScreenCaptureKit のストリームの開始、停止、エラー時の自動再接続（ディスプレイのスリープなど）も担当します。
- **認識スレッド**：区間ごとに whisper.cpp で文字起こしし、出力ファイルに追記します。
- **メインスレッド**：メニューバーとメニュー操作を扱います。

### コミット前のチェック

このリポジトリは公開を前提としています。
clone した後に次を実行し、コミット前のチェックを有効にしてください。

```sh
git config core.hooksPath .githooks
```

## 謝辞

- [whisper.cpp](https://github.com/ggml-org/whisper.cpp) と [whisper-rs](https://codeberg.org/tazz4843/whisper-rs)
- [OpenAI Whisper](https://github.com/openai/whisper)（音声認識モデル）
- [screencapturekit-rs](https://github.com/doom-fish/screencapturekit-rs)
- [tray-icon](https://github.com/tauri-apps/tray-icon) と [tao](https://github.com/tauri-apps/tao)

## ライセンス

[Apache License 2.0](LICENSE)
