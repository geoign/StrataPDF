# StrataPDF-cli：ウィンドウを出さない変換

`StrataPDF-cli.exe` は、PDF などの文書を Markdown と HTML に変換するコンソール用プログラムである。
アプリのテキスト表示にある「Markdown で保存」「HTML で保存」と同じ処理を、ウィンドウを開かずに行う。
段組み・図・ページ境界をまたいで段落をつなぎ直し、柱とページ番号を除いた本文を書き出す。

配布版の zip と `tools\install.ps1` の配置先では、`StrataPDF.exe` と同じフォルダーに置かれる。
スクリプトやエージェントから使うときは、このファイルを直接呼ぶ。
変換の処理そのものは `StrataPDF.exe` が持っており、`StrataPDF-cli.exe` は同じフォルダーの
`StrataPDF.exe` を起動して終了を待つだけの小さなプログラムである。二つは同じフォルダーに置いておくこと。

```powershell
StrataPDF-cli.exe convert paper.pdf                    # paper.md と paper_files\
StrataPDF-cli.exe convert paper.pdf --to md,html       # Markdown と HTML を同時に
StrataPDF-cli.exe convert *.pdf --to both -o out       # フォルダー内の PDF をまとめて
StrataPDF-cli.exe convert scan.pdf --ocr needed        # 文字の層がないページを OCR してから
StrataPDF-cli.exe convert scan.pdf --ocr needed --ocr-engine accurate   # 高精度の OCR で
StrataPDF-cli.exe convert paper.pdf --stdout           # Markdown を標準出力へ
StrataPDF-cli.exe check *.pdf                          # OCR が要る PDF を探す
StrataPDF-cli.exe ocr *.pdf --in-place                 # OCR を PDF に書き込む
StrataPDF-cli.exe --help                               # 全オプション
```

`check` と `ocr` は後の節「文字層の点検と OCR の書き込み」で説明する。

## 入力

PDF、EPUB、XPS / OXPS、CBZ、FB2、Markdown（.md）、テキスト（.txt）を受け付ける。
暗号化 PDF のパスワードは `--password` か環境変数 `STRATAPDF_PASSWORD` で渡す。

Markdown の画像は、その文書のフォルダー以下にあるものを読む。文書が Git リポジトリの中にあるときは
リポジトリ全体が範囲になり、`../figures/a.png` も読める。範囲の外のファイル、絶対パス、ネットワークのパス、
ジャンクションやシンボリックリンクの先にある画像は表示されない。

入力は複数並べられ、順に変換する。ファイル名の部分の `*` と `?` はプログラム側で展開するので、
ワイルドカードを展開しない PowerShell と cmd でも `*.pdf` と書ける。フォルダーを直接渡すとエラーになる。

## 出力

入力のファイル名から拡張子を除いた部分を `<stem>` とすると、出力は次のとおり。
置き場所は `-o` / `--out-dir` で指定したフォルダー（なければ作る）で、指定がなければ入力と同じフォルダーである。

| 形式 | ファイル | 画像 |
|---|---|---|
| Markdown（`md`） | `<stem>.md` | `<stem>_files\` に PNG で保存し、相対パスで参照する |
| HTML（`html`） | `<stem>.html` | 既定では data URI で埋め込み、1 ファイルで完結する。`--html-images files` にすると `<stem>_files\` を参照する |

形式は `-t` / `--to` で選ぶ。既定は `md` で、`md,html`、`both`、`all` のいずれかで両方を書き出す。
`--to` は繰り返してもよい。既存の出力ファイルは上書きする。ただし、今回の入力のいずれか、
または今回すでに書き出したファイルと出力先が重なる場合は、その入力の変換をエラーにする。
たとえば `原稿.md` から Markdown を作る場合は、`-o out` で別のフォルダーに出すか `--stdout` を使う。

Markdown では、ページの始まりを `<!-- page N -->` というコメントで示す。
数式は `--latex` を付けると LaTeX（`$$ ... $$`）になり、付けなければ画像のまま残る。
表は画像として切り出し、行と列が揃うものは Markdown の表（HTML では `<details>` 内の `<table>`）としても書き出す。
揃わないものは `<details>` に、セルを `|` で区切ったテキストで入れる。
横向きに組まれたページ（横長の表など）は、読める向きに回転した 1 枚の画像になる。
`<stem>_files\` に置く画像は、本文から参照されるものだけである。
出版社の表紙（"To cite this article" や利用条件だけのページ）は書き出さない。

書き出したファイルのパスは標準出力に 1 行ずつ出る。進行状況と警告は標準エラー出力に出る。
`-q` で進行状況を消せる。`--ocr` で指定した OCR の処理中にエラーが出た場合は、
その入力の変換結果を書き出さずに次の入力へ進む。

1 ページの読み取りが 30 秒で終わらないとき（構造ツリーの大きな PDF で MuPDF が止まることがある）は、
そのページを構造ツリーなしで読み直す。それでも終わらないページは除き、`warning: page N left out` を出す。
秒数は環境変数 `STRATA_PAGE_TIME_LIMIT` で変えられる（小数も可、0 で制限なし）。

`--stdout` を付けると、ファイルを作らずに結果を標準出力に出す。入力と形式はそれぞれ一つに限る。
画像は保存せず、リンクだけが残る。PowerShell で受け取るときは、日本語が化けないように先に
`[Console]::OutputEncoding = [Text.Encoding]::UTF8` を実行しておく。

## オプション

| オプション | 内容 |
|---|---|
| `-t`, `--to <形式>` | `md`、`html`、`md,html`（`both`、`all` も可）。既定は `md` |
| `-o`, `--out-dir <フォルダー>` | 出力先。既定は入力と同じフォルダー |
| `--stdout` | 標準出力へ書く（入力一つ・形式一つ） |
| `--html-images <embed\|files>` | HTML の画像の扱い。既定は `embed` |
| `--theme <auto\|light\|dark>` | HTML の配色。既定の `auto` は OS の設定に従う |
| `--page-markers` | HTML の余白にページ番号を出す |
| `--ocr <off\|needed\|scans\|all>` | OCR の範囲。既定は `off` |
| `--ocr-engine <standard\|accurate>` | OCR の方式。既定の `standard` は NDLOCR-Lite、`accurate` は高精度の Stockmark-OCR（次節） |
| `--ocr-device <gpu\|cpu>` | OCR を動かす装置。既定の `gpu` は GPU を使い、使えなければ CPU に戻る |
| `--latex` | 表示数式を LaTeX に変換する（Pix2Text MFR） |
| `--no-layout` | レイアウト解析モデルを使わず、規則だけで組む |
| `--keep-headers` | 柱・フッター・ページ番号を残す |
| `--keep-ruby` | 日本語のルビの行を残す |
| `--password <PW>` | 暗号化 PDF のパスワード |
| `-q`, `--quiet` | 進行状況を出さない |

## OCR と数式のモデル

`--ocr` の範囲は三つある。`needed` は文字の層がないページだけを読む。`scans` は他のプログラムが付けた
OCR の文字も置き換える。`all` はすべてのページを読む。OCR は NDLOCR-Lite の移植で、日本語と縦書きに対応する。

`--ocr-engine accurate` を付けると、高精度の OCR を使う。小さな視覚言語モデル Stockmark-OCR
（ストックマーク、Apache-2.0）がページを段落ごとに読み、その文字を NDLOCR-Lite が見つけた行に割り当てる。
行の位置・見出しや図の区別・柱の判定は NDLOCR-Lite のまま、文字だけがより正確になる。論文 273 ページを
PDF の文字の層と比べた試験では、読み落としを含む文字の誤り率が、和文で 1.9〜3.4% から 0.4〜1.8%、
英文で 2.4〜2.7% から 1.4〜1.9% に下がった（読み落としが大きく減る。縦書きはもともと少なく、
0.06% から 0.04%）。1 ページに GPU で 5〜20 秒、CPU では
1〜2 分かかる（文字の多いページほど長い。標準の OCR は数秒）。GPU は Vulkan で使い、独立した GPU が
あればそれを、なければ内蔵 GPU を選ぶ。
モデルが段落の一部を読み落としたときは NDLOCR-Lite の行で補い、2 行以上落としたページは
画像を少し小さくして読み直す。図・表・数式の中の文字は NDLOCR-Lite の読みを使う。
高精度で読んだページは、のちに標準の OCR を実行しても読み直さない。標準で読んだページは、
高精度を指定すると読み直す。

`--ocr off` のままスキャンのページがあると、そのページは画像として残り、警告がページ数を示す。
スキャンページに他のプログラムが付けた OCR の文字層があり、その品質が低いと判定したときは、
警告が `--ocr scans` を勧める（文字層は置き換えない限りそのまま使う）。
ただし、アプリで OCR 済みのファイルなら、その結果を `--ocr off` でも使う。OCR の結果はファイルごとに
`%LOCALAPPDATA%\StrataPDF\data\ocr` に保存され、アプリと CLI で共有する。`--ocr` を付けて実行しても、
今のモデルで読み終えているページは読み直さない。範囲に入るページのうち、前の版のモデルで読んだものは読み直す。
`ocr` コマンドで OCR を書き込んだ PDF は、ファイルに入っている記録をそのまま使う。

OCR と `--latex` のモデルは、初めて使うときに GitHub と Hugging Face から
`%LOCALAPPDATA%\StrataPDF\data\models` に取得する。取得中は標準エラー出力に大きさを示す。
高精度の OCR のモデル（約 1 GB）は https://huggingface.co/geoign/Stockmark-OCR-GGUF から取得する。

## 終了コード

| コード | 意味 |
|---|---|
| 0 | すべての入力を変換した |
| 1 | 変換に失敗した入力がある（ほかの入力は続けて変換する） |
| 2 | オプションの誤り |

## 文字層の点検と OCR の書き込み（check / ocr）

文献の山から OCR が要る PDF を探し、内蔵 OCR の結果を PDF そのものに書き込むためのコマンドが二つある。

```powershell
StrataPDF-cli.exe check papers\*.pdf                   # 1 ファイル 1 行で文字層の状態
StrataPDF-cli.exe check papers\*.pdf --json            # 同じものを JSON Lines で
StrataPDF-cli.exe ocr scan.pdf -o out                  # out\scan.pdf に OCR を書き込む
StrataPDF-cli.exe ocr papers\*.pdf --in-place          # 元のファイルを置き換える
```

`check` はページごとに文字層を判定し、次の数を出す。

| 種類 | 意味 |
|---|---|
| `no-text` | 文字のないスキャン |
| `outlined` | 文字がアウトライン（図形）で描かれ、テキスト層のないページ（字の大きさの図形が 100 個以上） |
| `broken-font` | フォントに ToUnicode がなく、文字を復元できない |
| `foreign-ocr` | 他のプログラムの OCR の文字が付いたスキャン（`poor` はそのうちほとんど読めないページ） |
| `strata-ocr` | StrataPDF の OCR を書き込み済みのページ |

最後に、`ocr` が何をするか（`-> ocr --scope needed` など）か、何も要らなければ `ok` を出す。
他の OCR の品質は、テキスト表示の判定（英文 4%・和文 1% を超える誤認識）と同じである。

`ocr` は、読むべきページを NDLOCR-Lite（`--ocr-engine accurate` なら Stockmark-OCR）で読み、
その文字を見えないテキスト層として PDF に書き込む。
どの PDF リーダーでも検索とコピーができるようになる。各ページには StrataPDF の OCR の記録
（`/PieceInfo /StrataPDF`）も入れるので、StrataPDF は次に開いたとき読み直さない。ファイルを移しても
名前を変えても同じである。ページの画像は変えない。表・図・地図の中の文字（セル、ラベル、地名）も
読んでテキスト層に入れる（`convert` の Markdown と HTML では、図は画像のまま残る）。
横向きに組まれたページ（横長の表）や逆さまに取り込まれたスキャンは、ページを正しい向きに回してから
読み、文字はページの上の向きのまま書き込む。

- 範囲は `--scope` で選ぶ。既定の `auto` は `check` の勧めに従う。文書全体の他の OCR が悪ければ
  `scans`（スキャンのページをすべて読み直す）、一部のページだけが要るなら `needed`
  （文字なし・アウトライン・壊れたフォント・ほとんど読めない OCR のページ）である。`all` は全ページを読む。
- 他のプログラムの OCR を置き換えるページでは、その隠し文字を先に除く。描画モード 3 の文字、
  不透明度 0 で描いた文字（HathiTrust）、ページ画像の下に描いた文字（一部の出版社）が対象で、
  除いたあともページの見た目が一字も変わらないこと（描き直して比べる）を確かめてから採る。
  見た目が変わるときは除かずに残し、`kept_hidden` に数える。
- OCR が文字を見つけなかったページ（図だけのページなど）には記録だけを入れる。
- 読み終えたページは飛ばすので、もう一度実行しても何もしない。ただし `--ocr-engine accurate` では、
  `check` が `ok` と判定する文書でも、標準の OCR で読んだページを読み直す。
- `--in-place` は元のファイルを置き換え、更新時刻は元のまま残す。新しいファイルを隣に書いて、
  開けること・ページ数が同じこと・書き込んだページが読めることを確かめてから置き換える。
  `-o <フォルダー>` は変わる入力だけを同じ名前で書き出す。どちらか一方を必ず指定する。
  `-o` の出力先が今回の入力や先に書き出したファイルと重なる場合はエラーになる。
- ページの OCR がエラーになった場合、その PDF は書き出さず、元のファイルを残す。ほかの入力の処理は続ける。
- 暗号化は外して書き出す。OCR の結果はディスクのキャッシュに保存しない（ファイル自身が持つ）。

標準出力には 1 入力 1 行で結果を出す（`--json` なら JSON）。JSON の主な項目は `result`
（`written`・`ok`＝何も要らない・`unchanged`＝読むページがなかった）、`ocr_pages`（読んだページ数）、
`layer_pages`（テキスト層を足したページ数）、`empty_pages`、`replaced`（他の OCR を除いたページ数）、
`kept_hidden`、`findings_after`（書き込み後の `check` の判定）。オプションは `--scope`、`--in-place`、
`-o`、`--ocr-engine`、`--ocr-device`、`--json`、`--password`、`-q` で、`StrataPDF-cli.exe ocr --help` に一覧がある。
終了コードは `convert` と同じ。

## StrataPDF.exe から呼ぶ場合

`StrataPDF.exe --headless convert ...`、`StrataPDF.exe convert ...`、`StrataPDF.exe --help` は、
ウィンドウを開かずにその場で変換やヘルプの表示をする。`StrataPDF-cli.exe` が内部で呼んでいるのもこの形である。
ただし `StrataPDF.exe` はウィンドウ用のプログラムなので、PowerShell と cmd はその終了を待たずに次へ進み、
終了コードも受け取れない。Git Bash は終了を待つ。スクリプトからは `StrataPDF-cli.exe` を使うこと。

`StrataPDF-cli.exe` を強制終了すると（Ctrl+C を含む）、変換中の `StrataPDF.exe` も一緒に終わる。

## ビルド

```powershell
cargo build --release -p strata-app -p strata-cli
```

`target\release` に `strata-app.exe` と `strata-cli.exe` ができる。`strata-cli.exe` は同じフォルダーの
`StrataPDF.exe` か `strata-app.exe` を起動するので、ビルド出力のままでも動く。配置では二つをそれぞれ
`StrataPDF.exe` と `StrataPDF-cli.exe` に改名する。GPU で OCR するには、同じフォルダーに `DirectML.dll` が要る
（ビルド出力には ort が置く）。高精度の OCR（llama.cpp）は、`llama.dll`・`ggml*.dll`・`mtmd.dll` が
同じフォルダーに、GPU と CPU のモジュール（`ggml-vulkan.dll`、`ggml-cpu-*.dll`）が `ggml-backends\`
にあるときに動く。ビルドには CMake・LLVM（libclang）・Vulkan SDK が要る（README.md）。
