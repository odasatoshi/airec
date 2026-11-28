#!/bin/sh
# target/release/airec → airec.app (画面収録・マイク権限をアプリ単位で持たせるため)
set -e
# 配布物にビルド環境のパス(ユーザー名)を残さない。RUSTFLAGS は .cargo/config.toml の rustflags を上書きするので -L も再指定
export RUSTFLAGS="-L /Library/Developer/CommandLineTools/usr/lib/swift/macosx --remap-path-prefix=$HOME=~"
export CFLAGS="-ffile-prefix-map=$HOME=~" CXXFLAGS="-ffile-prefix-map=$HOME=~"
cargo build --release
A=airec.app/Contents
rm -rf airec.app && mkdir -p $A/MacOS && cp target/release/airec $A/MacOS/
cat > $A/Info.plist <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>local.airec</string>
  <key>CFBundleName</key><string>airec</string>
  <key>CFBundleExecutable</key><string>airec</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>0.1.0</string>
  <key>LSMinimumSystemVersion</key><string>15.0</string>
  <key>LSUIElement</key><true/>
  <key>NSMicrophoneUsageDescription</key><string>マイク音声を文字起こしするために使用します</string>
</dict></plist>
PLIST
# 固定の自己署名証明書があればそれで署名(再ビルドしても画面収録等の権限が維持される)。無ければ ad-hoc
ID="airec local signing"; security find-identity -p codesigning | grep -q "$ID" || ID=-
codesign --force --sign "$ID" airec.app
echo "built: $(pwd)/airec.app"
