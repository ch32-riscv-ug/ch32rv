# ch32rv CLI 仕様: コマンド体系

- 互換は約束しない(§6)。契約は docs/freeze-decisions.ja.md が決める。ch32rv のコマンド体系、共通の契約(global、出力、exit)、コマンドごとの動きを書く。ここに書いたコマンドと flag は、すべて今の CLI にある
- 根拠: [requirements.ja.md](requirements.ja.md) の吸収マップ

## 1. 設計原則

1. **経路(route)を隠さない**。target への到達経路は debug probe / factory ISP / custom bootloader の 3 つで、可能な操作・device 発見方法・失敗モードが根本的に違う。probe 経路を top-level 動詞とし、他は `isp` / `boot` 名前空間にする。同じ `flash` 動詞を経路間で overload しない(capability 差がフラグ仕様に漏れて契約が壊れるため)。
2. **noun-verb 階層 + 高頻度動詞のみ top-level**。日常の書き込みループ(flash/verify/erase/reset/run/monitor)と緊急動詞(recover/doctor)だけを最上位に置く。
3. **fail-closed**。probe が一意に解決されない、target が曖昧、DB に無い、capability が無い——いずれも実行せず、候補と根拠を出して固有の exit code で止まる。「最初に見つかった 1 台」に暗黙 fallback しない。
4. **全 command に `--json`**。進捗・再試行・警告は NDJSON の別 stream。text 出力を機械に解析させない。
5. **破壊操作は明示**。erase 範囲・unprotect(全消去を伴う)・firmware update・mode 切替は確認プロンプトを持ち、`--yes` で省略できる。`--non-interactive` 時は `--yes` が無ければ拒否。
6. **変えるより足す**。command・flag・JSON field・exit code は、足して済むなら足す。互換の約束ではない(§6)。

## 2. コマンドツリー(完成形)

```text
ch32rv
├─ flash <file>                書き込み(erase/verify/reset/confirm-run policy)     [probe-rs download, wlink flash, LinkUtility]
├─ verify <file>               照合のみ                                            [probe-rs verify]
├─ read                        メモリ/flash 読み出し・dump・blank check            [wlink dump, minichlink -r, LinkUtility]
├─ write                       生メモリ/領域書き込み(上級)                        [minichlink -w, wlink write-mem]
├─ erase                       消去(chip/region/range)                            [各 tool]
├─ reset                       リセット(run/halt/dm) + --confirm-run              [wlink reset]
├─ run <elf>                   書き込み+実行+出力監視+target の結果(exit 0 / 60〜62)  [probe-rs run/attach]
├─ recover                     診断+復旧(auto/power-off/nrst/unprotect/unbrick) [wlink erase --method, minichlink -u, LinkUtility]
│
├─ probe                       probe 本体の管理
│  ├─ list                     一覧(型番/FW版/mode/serial/使用中/driver)          [wlink list, probe-rs list]
│  ├─ info                     詳細 + 既知不良 FW 判定 + IAP 滞留検出              [wlink status]
│  ├─ power <3v3|5v> <on|off>  電源出力                                            [wlink set-power, minichlink -3/-5/-t/-f]
│  ├─ power cycle              電源再投入
│  ├─ mode <get|set>           RISC-V / DAP 切替                                   [wlink mode-switch]
│  └─ firmware <info|check|update|exit-iap>  版の解釈・不良版検出・IAP 書込・IAP から出る  [wlink-iap, LinkUtility]
│
├─ target                      target の識別と不揮発設定
│  ├─ list                     target に届く場所の一覧(既定では attach しない)
│  ├─ info                     chip ID/SKU 候補/UID/容量/保護/option 要約          [minichlink -i, LinkUtility]
│  ├─ option <get|set|reset|write-raw>  構造化 option bytes                        [minichlink -d/-D/-S/-N/-n, LinkUtility]
│  └─ protect <on|off>         読み出し保護                                        [wlink protect/unprotect, minichlink -p/-P]
│
├─ dbg                         実行制御ワンショット
│  ├─ halt [--reset] / resume / step [N]                                           [wlink halt/resume, minichlink -a/-A/-e]
│  ├─ regs / reg <read|write> <name>                                               [wlink regs]
│  └─ dmi <read|write>         DM レジスタ直接操作(expert)                        [minichlink -s/-m, wlink write-reg]
│
├─ monitor [--source auto|uart|sdi|dmdata|dmseq|rtt|fixture-uart|hid]   実行時 I/O(sdi 以外は双方向)
│  ├─ list                     monitor 候補 port の列挙
│  └─ sdi <on|off>             SDI print の有効/無効                               [wlink sdi-print]
│
├─ gdb                         GDB server(attach 時 flash 非改変)                [WCH OpenOCD, minichlink -G, probe-rs gdb]
│
├─ isp                         factory ISP 経路                                    [wchisp, WCHISPTool_CMD]
│  ├─ list / info / enter / reset
│  ├─ flash <file> / verify <file> / erase
│  └─ config <get|set>
│
├─ boot                        custom bootloader 経路                              [dfu-util, rv003usb, uf2conv]
│  ├─ dfu <flash|info>
│  ├─ hid flash <file>
│  ├─ iap <flash|select|reboot>
│  └─ uf2 <flash|convert>
│
├─ ota                         ネットワーク経路(走っているスケッチへ。§4.13)       [espota.py]
│  ├─ flash <file>
│  └─ list                     UDP 方式で書けるボードを探す
│
├─ db                          target DB の閲覧
│  ├─ list                     SKU 一覧(verified 区別)                           [probe-rs chip list]
│  └─ info <sku>               geometry/領域/option layout/provenance              [probe-rs chip info]
│
├─ capabilities                probe×FW×target×operation の可否 matrix
├─ doctor                      環境診断と次の一手(--emit-udev)
├─ version                     tool/contract/DB/stub の版(--json)
├─ complete <shell>            shell 補完
│
├─ arduino                     Arduino IDE 統合(machine 向け)
│  ├─ discovery                Pluggable Discovery(stdio JSON)
│  ├─ monitor                  Pluggable Monitor(stdio JSON)
│  └─ size <elf>               スケッチの大きさ(recipe.advanced_size 用の JSON)
│
└─ broker                      probe ごとのブローカー(§4.12)
   └─ endpoint                 ブローカーの待ち受けの場所(--json)
```

## 3. 共通契約

### 3.1 グローバルオプション

| flag | 値 | 既定 | 説明 |
|---|---|---|---|
| `--probe <selector>` | §3.4 | (一意なら自動) | probe の選択。複数一致は exit 14 |
| `--chip <SKU\|family>` | 例 `CH32V203C8T6` | 自動検出 | 検出と矛盾したら exit 23(fail-closed)。`Session::attach` が chip_id と `--chip` 名を DB family へ解決し、要求名が DB にあり検出 family と不一致なら `target-ambiguous`(23)。**名前は SKU / family / series の完全一致(大小無視)だけ**(docs/freeze-decisions.ja.md §1。型番の前方一致はしない)。family / series は family で、SKU は下の「型番の照合」の規則で照合する。**空の `--chip` は usage(exit 2)**。**`--chip auto`(大小無視)は「`--chip` 無し」と同じ**(常に `--chip {build.ch32rv_chip}` を渡す recipe が、DB に無い板で自動判定を値として頼めるように。`CH32RV_CHIP` と config の `[defaults] chip` でも同じ)。自動判定での失敗: debug の pin に何も居ない → `target-no-response`(20)、読んだ chip id が DB に無い → `target-not-in-db`(20)、見つけた family を書く手段が無い → `capability-unsupported`(24)。monitor の `chip` 設定も同じ照合(`auto` が既定)。**DB に無い名前は `target-not-in-db`(exit 20)で停止する**(検証できない名前を受理すると、`--chip` を付けたのに刺さっている別チップへ黙って書くことになるため)。未発売の gap series はここに落ちる。省略すれば自動検出 |
| `--allow-other-chip` | | off | 別のチップ向けと名乗る像も書く(下の「像の対象」)。`--chip` と実物の照合は残る |
| `--db <FILE>` | `CH32RV_DB` | 内蔵 DB のみ | 内蔵 device DB に CSV overlay を重ねる(列は `generated/skus.csv` と同じ)。**同名 SKU / 同一マスク device_id は overlay が勝つ**(in-tree `provisional/skus.csv` は穴埋め専用で逆)。overlay 行は `provisional: true` + `sku-provisional` warning。読めない/有効行なしは usage(2)。出荷テーブルに無い部品を試す逃げ道 |
| `--core <n>` | 0.. | 0 | H417 の core 選択。`--core 1` は `gdb`・`dbg`（`halt --reset` 除く）・`read` に対応（WCH-Link でも OEP の probe でも）。その他の操作・index 2 以上は exit 24 |
| `--speed <low\|medium\|high\|kHz>` | | high | kHz 指定は近い段階に丸めて warn(段階の公称値 6000 / 4000 / 400 kHz で判定)。**公称値は線上の速さではない**: WCH-LinkE fw 2.22 + CH32L103 の実測(wch-protocols link-to-target §5)では high = flash の Program 経路だけ速く(L103 約 2.5 MHz、V203 約 10 MHz)それ以外約 0.89 MHz、medium = 約 0.89 MHz、low = 約 0.47 MHz(V203 も medium / low は同じ)。high と medium の差は flash 書込みの速さだけ(pattern-4k の全体で L103 0.48 s / 0.63 s / 0.87 s、V203 high 0.40 s)。debug の線を使わない `isp`(`--entry probe` を除く)と `boot` には当てはまらない |
| `--connect-under-reset` | | off | NRST を押さえて attach する。WCH-Link: LinkE の RstOut で RST の線を low にし、押さえたまま AttachChip して haltreq を立て、離してすぐ AttachChip し直す(reset の後は AttachChip が要る)。起動直後にデバッグのピンを取る firmware が走る前に止めるためのもの。RST を target の NRST に配線していなければ、通常の attach と同じになる。OEP の probe: ポートの NRST の線(label `<port>.nrst`)を attach の reset TLV で押さえる。OEP の probe の `flash` は、これが無くても、通常の attach に target が答えず NRST の線があれば、押さえて attach し直す(warning `attached-under-reset`) |
| `--attach-wait <秒>` | | なし | その時間まで attach を繰り返し、答えたらすぐ hart を止める。その間に target の電源を入れ直すか RESET を押す。起動待ち(`setup` の delay、`CH32RV_BOOT_HOLD_MS`)の後に眠る・デバッグのピンを取る firmware を、probe が NRST を引けないボードで止めるためのもの。止めたまま仕事をするコマンドに付ける(`--attach-wait 10 recover --method unbrick --yes`)。WCH-Link と OEP。OEP の probe の `flash` では、`--connect-under-reset`(自分で繰り返す)と一緒なら exit 24 |
| `--release-dm` | | off | 終わるときに DMCONTROL を 0(dmactive = 0)にする。走らせる reset(`reset`、`flash` などの `--reset run`)をしたときは、通常どおり LinkE の soft reset と resume をして(`--confirm-run` もその後)、終わるときに、選ばなかった hart を resume → DMCONTROL = 0 → NRST(LinkE の RstOut)でもう一度 reset し、その後は DetachChip も送らない。RST を NRST に配線していなければ 2 度目の reset は起きない。H417 では、LinkE の attach が残した core 1 のデバッグモード(CSTAR1 bit12)が reset をまたいで残り、core 0 の WAKEIP で起きなくなる。DM を止めてから system reset すると、深い眠り(CSTAR1 = 0xC000)に戻る(ArduinoCore-CH32RV の実測)。DM を止めてから LinkE の soft reset をかける順では、DM が戻り core 0 が止まっていた。WCH-Link のみ。OEP の probe へ行くコマンドでは exit 24 |
| `--pins <ROLE=PIN,...>` | | なし | OEP の probe のピンを役目ごとに名指す(`swdio=<pin>,swclk=<pin>`、1 線は `swio=<pin>`、`nrst` / `rx` / `tx`)。口の label の代わりに使う。OEP の probe へ行かないコマンドでは exit 24(`arduino monitor` はアドレスを IDE から受けるので断らない) |
| `--json` | | off | 結果を JSON で stdout へ(§3.5) |
| `--progress <bar\|ndjson\|none>` | | bar(tty)/none | 進捗の出力形式。ndjson は stderr へ |
| `--non-interactive` | | off | 対話プロンプトを全て拒否に変える |
| `--yes` | | off | 破壊操作の確認を省略 |
| `--lock-timeout <s>` | | 10 | probe が使用中のときの待ち時間(§3.7)。WCH-Link は device lock、OEP の probe は他の host の session の lock(lease)を待つ。取れなければ exit 13 |
| `--timeout <s>` | | 3秒(`isp` は 5 秒、OEP の TCP は 15 秒) | transport timeout(probe との転送 1 回の上限)の上書き。WCH-Link、OEP の probe(コマンドとブローカーの間、そのコマンドが起動したブローカーと probe の間)、`isp`。`boot` には当てはまらない |
| `--duration <s>` | | Ctrl-C まで | streaming コマンド(`monitor` / `run`、`flash --monitor`)の実行時間。ほかのコマンドには当てはまらない |
| `--capture <path>` | | - | USB transaction（bulkおよびHID feature report）をNDJSONで記録(replay fixture用) |
| `--replay <path>` | | - | 記録した capture を HW 無しで再生(`enumerate`〜転送を fixture から供給)。`--capture` と排他。CI/バグ再現用 |
| `--dry-run` | | off | device を開かず計画のみ表示。対応は `probe firmware update`(image の版・USB id・frame 数を出して終了)、`boot hid flash`、`boot dfu flash`(書く byte 数と block 0 の番地)、`boot iap flash`、`boot uf2 flash`(書く byte 数と先頭番地)、`ota flash`(`ch32rv-ota://` は HELLO だけ送り、型番・空き・パスワードの有無まで確かめる。`espota://` には何も送らない)だけ。**ほかのコマンドは device に触れる前に exit 2(usage)で断る** |
| `-v` / `-q` | 重ね掛け | | 冗長度 |

**像の対象**: 像がどのチップ向けかを名乗っていれば、像を書くコマンド(`flash`・`run`・`isp flash`・`boot hid|dfu|iap|uf2 flash`・`boot uf2 convert`・`ota flash`・`recover --image`)は書く前に照合し、合わなければ exit 23。名乗り方は 2 つで、どちらも ArduinoCore-CH32RV が入れる:

- ELF の `.ch32rv.info`(読み込まれない section。`名前=値` の行)の `chip=<系列>/<型番>`。型番を選ばないボードは `<系列>/ANY`。
- 像の先頭から 0x18 の 8 バイトの印(`.bin`・`.hex`・`.uf2` にも残る。上の section が無いときに見る)。「CH32」を除いた型番(`V307VCT6`)、型番を選ばないボードは系列の 4 文字と 0x00 が 4 つ。印とみなすのは、先頭が英大文字 1 つと数字 3 つ、残りが英大文字と数字か全部 0 で、系列が DB にあるときだけ。場所はベクター表の予約欄 6・7(CH32H41x は core が空けている)。

照合のしかた:

- `--chip` があるとき: device を開く前に、像と `--chip` を family で比べる。実物とは `--chip` も像も照合する。
- 実物の chip id とは、`--chip` と同じ規則で比べる(型番は下の「型番の照合」、`ANY` と DB に無い型番は系列の family で)。`--chip` が無くても(`auto` も)同じ。UDP の OTA は HELLO の `系列/型番` と比べる(どちらかが `ANY` なら系列で)。
- 実物が何かを知らせない経路(`boot dfu`・`boot iap`・`boot uf2`・espota)では、像と `--chip` の比較だけ。
- 名乗らない像(ch32fun など、ほかの道具で作ったもの)は照合せずに書く。引数は要らない。UDP の OTA で `--chip` も無いときだけ `image-chip-unknown` の warning を出す。section が名乗る系列が DB に無い ELF も同じ warning だけ。
- 承知の上で別のチップ向けの像を書くときは `--allow-other-chip`(複数の系列で動く像など)。像の対象を見なくなるだけで、`--chip` と実物の照合は残る。

**型番の照合**: `--chip` の型番と実物、像の名乗る型番と実物は、同じ規則で比べる。経路(WCH-Link、OEP の probe、ISP、HID の bootloader、UDP の OTA)でも、書かないコマンド(`erase`、`target protect`、`monitor` など)でも同じ:

1. 同じ型番(device id で区別できない型番も): そのまま進む。
2. 系列(series)が違う: exit 23(`target-ambiguous`)。
3. 系列は同じで、割り込みベクターの並びが違う: フラッシュに余裕があっても exit 23。今は CH32V203 だけにあり、CH32V203RBT6(EVT の `CH32V20x_D8`)とほかの CH32V203(`CH32V20x_D6`)は互いに断る。CH32V203CCT6 は CH32V205 と同じ石なので、ほかの CH32V203 とは互いに断る。並びは ch32-device-data の `evt_variants.csv` から作った表(`vector_layout.csv`)で引く。
4. 系列は同じで、実物のフラッシュか RAM が小さい: exit 23。比べるのは DB の定格(`flash_bytes`・`sram_bytes`)で、option bytes での配分は見ない。
5. それ以外(同じか大きく、並びも同じ): `chip-part-differs` の warning に両方の型番と大きさを出して進む。CH32V307VCT6 を選んで実物が CH32V307RCT6 のときなど。

- 3 と 4 のメッセージには、両方の型番と大きさ、断った理由を出す。
- chip id が複数の型番を残すときは、そのすべてで上の規則を満たすときだけ進む。
- UDP の OTA で比べる相手は、ボードの答える型番、つまり走っているスケッチの対象で、石から読んだものではない。小さい品向けのスケッチが走っているボードは、その品として照合する(メッセージにもそう出す)。
- DB に device id の無い型番(CH32V103C8U6 など)は、読んだ石そのものかもしれないので、5 に当たっても warning を出さない。
- 消去や書き込みの範囲は、選んだ型番ではなく実物の大きさで決まる。

### 3.2 環境変数

| 変数 | 対応 flag |
|---|---|
| `CH32RV_PROBE` | `--probe` |
| `CH32RV_CHIP` | `--chip` |
| `CH32RV_DB` | `--db` |
| `CH32RV_NON_INTERACTIVE` | `--non-interactive` |
| `CH32RV_OTA_PASSWORD` | `ota flash --password` |

flag > 環境変数 > 設定ファイル > 既定値。

切り分け用の環境変数(契約の外。値も意味も予告なく変わりうる):

| 変数 | 働き |
|---|---|
| `CH32RV_PORT_SPEED` | `off`、または速さの並び(`921600,500000`): ブローカーが UART bridge の probe との serial を上げるとき(oep-if-link §3 port_speed)に試す速さ。未設定は 500000 だけ(利用者が明示しなければ 500000 より上を試さない。候補は host が決める、oep-if-link §3)。500000 より上を並べたときは、各方向 1 秒の確かめを通ったときだけ使う。切り分け用で、契約の外 |
| `CH32RV_USB_TRACE` | file の path: OEP の vendor bulk の書き込みと IN の完了を 1 行ずつ記録する |
| `CH32RV_MONITOR_LOG` | file の path: `arduino monitor` の命令・返事・session の出来事を記録する(§4.11) |
| `CH32RV_OEP_TRACE` | file の path: OEP の要求と答えを 1 行ずつ記録する(時刻、pid、向き、corr、fn / op / session_id / payload の長さ、payload の先頭)。ブローカーの上流の分は、ブローカーを起動したプロセスの環境に置く(切り分け用、契約の外) |

help に出ない flag(`flash --programmer auto|loader`、`gdb --openocd`)も契約の外。`--programmer loader` は stub の代わりに ch32rv の RAM loader で書く切り分け用、`--openocd` は OpenOCD の引数から読み替えたとき(§4.6)に付く内部用。

### 3.3 設定ファイル

`./ch32rv.toml`(プロジェクト)→ OS の設定の場所の `ch32rv/config.toml`(ユーザ。Linux は `$XDG_CONFIG_HOME`、無ければ `~/.config`。macOS は `~/Library/Application Support`。Windows は `%APPDATA%`)の順で探索。`[defaults] chip` は `--chip` も `CH32RV_CHIP` も無いときに使う。probe の別名(`--probe name:<別名>`)と既定値のみを持つ。挙動を変える隠し設定は置かない。

```toml
[probes]
bench-01 = "1a86:8010:434A124C5596"
bench-02 = "topology:3-1.4.2"
bench-03 = "oep://50029191fe34/v003?via=tcp:192.168.1.40:7450"

[defaults]
chip = "CH32V203C8T6"
```

### 3.4 probe selector 書式

```text
--probe <selector>
  VID:PID[:SERIAL]      canonical(probe-rs 互換)。例 1a86:8010:434A124C5596
  serial:<sn>           serial だけで指定
  <sn>                  serial をそのまま(英数字だけで数字を 1 つ以上含むもの)。例 FBC18F0680B0
  name:<alias>          設定ファイルの別名(値は下のどの形でもよい。?via= 付きの住所も書ける)
  topology:<bus>-<ports>  USB の位置(固定 hub の物理 port。HIL lane 用)
  <IDE の住所>          IDE の port の住所をそのまま: probe の serial port(/dev/ttyACM0、COM3。symlink 可)、
                        wchlink://<serial>、oep://<probe>[/<port>[/<target>]][?via=<経路>]
```

`--probe` は debug probe(WCH-Link、OEP の probe)だけを名指す。書き込み先の住所(`ch32rv-hid://`、`ch32rv-app://`、`ch32rv-isp://`)は probe ではないので、`--probe` では exit 2 で断り、`isp` / `boot dfu` / `boot hid` の `--device` に渡す(§4.7、§4.8)。ただし `flash` だけは、`--probe` の書き込み先の住所をその経路(`isp flash` / `boot hid flash`)で書く(下の「`flash --probe <書き込み先の住所>`」。arduino-cli が port のプロトコルをまだ知らないと `serial` の書き込み手順で呼ぶため)。

`oep://` の住所(oep-spec host ガイド §5.3)は、場所(probe の unit_id、口、target)と、そこへ届く経路 `via` からなる。`via` は場所の一部ではない。

| `via` | 経路 |
|---|---|
| 無し | ch32rv が選ぶ。USB にその unit_id(serial)の OEP の device があれば USB(vendor bulk → HID → CDC の順。vendor bulk をほかのプログラムが使っていれば 3 秒まで待ち、それでも遅い経路になったときは理由を note で出し、broker.log にも残す)、無ければ DNS-SD で unit_id を探して TCP |
| `usb` | USB の経路のどれか(vendor bulk → HID → CDC の順)。USB に無ければ止まる |
| `bulk`、`hid`、`cdc` | USB の、その種類の経路だけ |
| `net` | DNS-SD で見つけた TCP だけ(IP が変わっても unit_id で届く) |
| `tcp:<host>:<port>` | そのアドレスと port の TCP。IPv6 は `[...]` で囲む。mDNS の届かない所(NAT の裏、WSL 2、VM)はこれで書く |
| `tty:<path>` | OS の serial port(`/dev/ttyACM0`、`/dev/serial/by-id/...`、`COM3`)。USB-UART の変換のように unit_id で見つけられない経路 |

- どの経路でも、開いたら confirm と fn 0 の describe の unit_id が `<probe>` と同じか(大小は区別しない)を確かめ、違えば使わない(書込みなどの前に止まる)。
- 住所は `?` から後を先に外してから、場所を `/` で割る(`tty:` の値は `/` を含む)。`via` の値の `?`、`#`、`&`、`%`、空白は `%XX` で書く。query は `via` の 1 つだけで、知らない名前の query を持つ住所は exit 2 で断る。
- ブローカーの key(この PC での probe の持ち主)は unit_id で決まり、`via` によらない(docs/oep-host.ja.md §7.2)。すでに動いているブローカーが別の経路で probe を持っているとき、`via` を付けた住所はその経路を守れないので、`--lock-timeout` までブローカーが終わるのを待ち(最後のコマンドの少し後に終わる)、終わらなければ exit 13 で断る(`via` 無しならそのブローカーを使う)。
- `probe list` / `target list` / discovery は、`via` の無い形を 1 つの場所につき 1 行出す。
- unit_id を知らないときは、serial port の path をそのまま `--probe` に渡してよい(道具の便利機能)。WCH-Link のものでない serial port は OEP の probe として開く(unit_id は確かめない)。
- 環境変数 `CH32RV_OEP_TRANSPORT` は無い(`via=bulk|hid|cdc` で選ぶ)。

- **`index:` は無い**: 一覧の順番で選ぶ書き方は、機器の増減で別の probe を指しうるので持たない。`probe list` / `target list` の ADDRESS をそのまま渡す。
- **OEP の復旧**: `--connect-under-reset` は、リセットを押さえたままの attach を最大 4 回やり直し、族が分からない rvswd では SWCLK の休ませ方を probe の自動と low の両方で試す(CH32L103 は high で休ませると DM がリセットされる。離した直後に止められるかは firmware との競争で、1 回では通らないことがあった)。`recover --method nrst [--image <FILE>]`(OEP)は、NRST を押さえて止めたあと、リセットベクタのページを先に DMI で消し(壊れた firmware がもう起動しない)、残りを RAM loader で書く: `--image` を渡せばそのイメージ、無ければ消去済みの値(DB の erased_word)で code flash 全体。読み出し保護があれば、外して全消去する。実機: L103(RP2350、`--pins swdio=0,swclk=1,nrst=2`)で `--connect-under-reset target info` 3 回とも通り、`recover --method nrst --image` も 1 回で書けた。
- **OEP の口と `--pins`**: 口は `channel.{}.label` の `S.N` だけが名付ける(`S` は英字で始まる英字・数字・`-` の 1〜16 文字、`N` は英字・数字・`-`・`_`)。ラベルは書いたとおりの大小文字で表示し、比べるときは ASCII の大小文字を区別しない。名前の無い口と `any` は無い(住所はいつも全部を書く)。名前つきの口が無い probe は `target list` と discovery に出ない。住所でないシリアルポートの path を渡したときは、名前つきの口がちょうど 1 つならそれを使う(道具の便利機能)。ラベルの無い probe には `--pins swdio=<pin>,swclk=<pin>[,nrst=<pin>]`(1 線は `swio=<pin>`、UART は `rx` / `tx`)でピンを直接指定する。ピンは probe の channel の名前(fn 0 の describe の `channel_name`、`GPIO0` など)か番号。`--pins` を付けるとラベルは読まず、`oep://<probe>`(probe 自身)とも組み合わせられる。
- **OEP の一覧**: `probe list` / `target list` / discovery は、USB に無い OEP の probe も `oep://<unit id>[/<port>]` で出し、TOPOLOGY は `network`、MODEL は describe の model(`OEP probe (esp32)`)。両方から届く probe は `oep://` と USB の位置の 1 行で、JSON の `tcp` にネットワークの経路も出す。
- **IDE の住所はそのまま**: IDE の port の住所は、形で見分けられる(`://` を含む URL、`/` で始まる path、`COM<n>`、`\\.\…`)ので、前置き無しでそのまま `--probe`(debug probe)/ `--device`(書き込み先)に渡す(recipe は `--probe "{upload.port.address}"` か `--device "{upload.port.address}"`)。`wchlink://<serial>` は `serial:`、`wchlink://usb-<bus>-<ports>` は `topology:` と同じ。serial port の path は `probe list` の `ports` から逆引きする(Linux は sysfs で USB の位置まで辿るので serial 番号の無い Link でも決まる。Windows / macOS は OS が port の裏の USB を VID/PID/serial でしか教えないので、serial 番号の無い同 VID:PID が 2 台あると曖昧 = exit 14)。比較は unix で symlink を解き(`/dev/serial/by-id/…` 可)、Windows で `\\.\` を外して大文字小文字を畳む。`wchlink://` は serial で device を直接指す。どの probe の port でもなければ exit 10。

- serial を持たない device(ISP mode 等)は `VID:PID:` (空 serial)と topology で選ぶ。
- 解決結果が 0 台なら exit 10、2 台以上なら exit 14 で候補一覧を出す。
- `probe list --json` が selector に使える全 key を出力する。

### 3.5 出力契約

- **stdout**: 結果。`--json` 時は単一の JSON object のみ。human 出力時も結果のみ。
- **stderr**: log・進捗・警告。`--progress ndjson` 時は 1 行 1 event の NDJSON。
- **streaming command(`monitor` / `run` / `flash --monitor`)の target 出力**: human 時は stdout へ生 byte。`--json` 時は stdout を envelope に譲り、stderr へ `{"ev":"output","source":"<uart|sdi|dmdata|rtt|semihosting>","data":"<text>"}` を 1 chunk 1 行で流す(`data` は UTF-8 文字境界で分割、不正列は U+FFFD)。envelope は stream の終わり(`--duration` 満了 / semihosting exit)に 1 つ。
- JSON には必ず `contract`(契約版。`ch32rv-contract` の `CONTRACT_VERSION`。下の例の値はその一例)と `ok` を含む。schema は `docs/contract/` に置き、CLI の版とは独立に versioning する。`result` を出すコマンドは、すべて `docs/contract/commands.schema.json` に形がある(`cmd` で引く)。
- **`--unprotect`(読み出し保護を外してから書く)**: `flash`(WCH-Link / OEP)、`isp flash`、`boot hid flash`、`boot dfu flash`、`boot uf2 flash`、`boot iap flash`、`ota flash` のどれも受ける(後ろの 3 つでは何もしない。保護を外す手段も、知る手段も無い)。chip が読み出し保護されていれば外し(code flash は全部消える)、その後に書く。保護が無ければ何もしない。利用者が明示して選ぶものなので、それ自体を同意とみなし、`--non-interactive` でも `--yes` は要らない。`--erase chip` と一緒でもよい。経路ごと: debug probe は書く前に `target protect off` をこの ch32rv の子 process で走らせる。ISP は bootloader の WriteConfig で RDPR を外し、読み直して外れたのを確かめ、bootloader を抜けて chip を reset する(保護を外した設定が効くのは次の reset から。同じ session で書くと照合がまた失敗した。CH32X035G8U6、bootloader 2.60、Windows、2026-11-27)。そして BOOT で入れ直すよう案内し(stderr)、同じ USB の位置に bootloader が戻るのを少なくとも 60 秒待って書く。reset の後は `read-protect off` で、書き込み・照合・起動まで通った。HID の bootloader は保護を外せないので、保護されていれば外し方(debug probe の `recover --method unprotect`)を添えて断る。DFU(アプリ自身が書く)では何もしない。`--unprotect` が無いときは、debug probe と ISP は保護を書く前に見つけて exit 21(`target-protected`)で断る(以前は debug probe では転送の fault、ISP では照合の不一致で終わっていた)。出荷時に読み出し保護の掛かった板がある(PPVision の CH32X035 や一部の開発ボード。WeAct の CH32X035 は掛かっていない)ので、最初の書き込みでこれに当たることがある(2026-11-27、Windows で BOOT キーから入れた ISP。保護中でも BOOT キーで入れた bootloader は列挙され、書き込みを受けて照合で失敗した)。OEP の CH32V203 で、保護を掛けてからの `flash`(断る)、`flash --unprotect`(外して書き照合)、保護の無いときの `--unprotect`(何もしない)、`--unprotect --erase chip` を確かめた。ArduinoCore-CH32RV はツールメニューの「Remove Read Protection Before Sketch Upload」で渡す。
- **`flash --probe <書き込み先の住所>`**: IDE は選ばれた port をそのまま `--probe` に渡すので、`flash` は書き込み先の住所も受ける。`ch32rv-app://`・`ch32rv-isp://`・`ch32rv-bootloader://WAIT_FOR_BOOT` は `isp flash --entry auto --device <住所>`、`ch32rv-hid://` は `boot hid flash --device <住所>` として書く(0.35.9 までは「debug probe ではない」と exit 2 で断っていた)。ほかのコマンドの `--probe` では、今までどおり断る。
- **`flash --probe <アプリの serial port>`**: `--probe` の serial port が、WCH-Link や OEP の probe のものではなく、走っている CH32RV のアプリ(名前 `CH32RV` の DFU run-time interface を持つ device)のものなら、`isp flash --entry auto --device <port>` として書く(erase / verify はそのまま、reset は run だけを run に、他は bootloader に残す)。IDE は選ばれた port をそのまま `--probe` に渡すので、アプリの CDC(Windows の COMx)を選んでも書ける。以前は OEP の probe とみなして話しかけ、タイムアウトした(Windows で「セマフォがタイムアウトしました」)。
- `flash` の結果は経路(`isp flash`、`boot dfu flash`、`boot hid flash` を含む)によらず `result.flash` の 1 つの形。envelope の `cmd` は利用者が実行したコマンド(`flash --probe ch32rv-hid://…` なら `flash`、待つポートで HID に回った `isp flash` なら `isp.flash`)で、経路は `result.flash.programmer`(`stub` / `isp` / `hid` など)が言う(0.55.0 までは回った先の経路の名前を `cmd` にしていて、同じ呼び出しでも回る前の失敗と後の結果で `cmd` が違った)。検証の結果はどのコマンドでも `verified`(bool。検証しなかったら null)。
- WCH-Link と OEP の `flash` は、chip id(型番の `--chip` で絞る)で型番が 1 つに決まると、`result.flash.sku` に型番を入れ、human の要約の行で family の代わりに型番と大きさを出す。`--chip` が family / series なら、それも括弧に添える(`flashed 65536 bytes to CH32V203C8T6 (64 KiB flash, 20 KiB SRAM; --chip CH32V20x) over OEP in 5.03 s: …`)。`--chip` が family / series のまま書くのは、どの品でも動くイメージを書くために選ぶこともあるので、型番を名指すよう勧めはしない。決まらなければ今までどおり family。
- 型番の `--chip` は §3.1「型番の照合」の規則で照合する(0.68.0 までは、同じ系列でも型番が違えばすべて exit 23)。WCH-Link でも OEP の probe でも同じ(OEP の `flash` は 0.33.0 まで family だけで照合していた)。
- `isp flash` / `isp verify` / `isp info` も、bootloader の Identify から型番を引く。Identify の `chip_id` は DB の device id の 2 バイト目(`0x035e0601` → `0x5e`)で、`device_type` が決める family の中で引く(`device_type` と family の対応は `ch32rv_isp::db_families`。V103 は id がこの形に合わないので引かない。H417・V407・M030・X315 は `device_type` が未確認で引かない)。型番が決まれば要約の行と `isp info` の `chip:` に型番と大きさを出し、JSON は `result.flash.sku` / `result.sku`。型番の `--chip` は §3.1「型番の照合」の規則、family / series の `--chip` は family で照合し、合わなければ書く前に exit 23(`target-ambiguous`)。引けない `device_type` では照合しない(今までどおり)。CH32X035F8U6(BTVER 2.60)で、`--chip CH32X035` で `flashed 63488 byte(s) through the ISP bootloader (CH32X035F8U6 (62 KiB flash, 20 KiB SRAM; --chip CH32X035) at topology:3-3.2), …` を確かめた(2026-11-24)。

```json
{"contract":"5","ok":true,"cmd":"flash",
 "result":{"flash":{"bytes":16700,"family":"CH32V20x","programmer":"stub","skipped":false,
                    "scope":"sector","verified":true,"running":true}}}
```

- **語彙の読み方**:
  - `error.code` と NDJSON の `ev` は開いている。値を足すことがあり、知らない `ev` の行は読み飛ばす。知らない `error.code` は §3.6 の帯の意味で扱う。
  - `error.kind` と `warnings[].code` は開いた語彙。名前を別の意味で使い回さない。足すことはある。知らない `kind` は同じ `error.code` の帯の意味で扱う。
  - warning は `ok` を変えない。`--json` では warning はすべて `warnings[]` に出し、stderr には出さない。
  - `msg` と `hint` は人向けで、文面は約束しない。

NDJSON event(stderr)の例。**再試行は必ず event として可視化する**(「16.7 KB で固まる」問題の運用要件):

```json
{"ev":"phase","name":"erase","total":12}
{"ev":"progress","phase":"program","done":8192,"total":16700}
{"ev":"retry","phase":"program","attempt":2,"cause":"transport-timeout"}
{"ev":"warn","code":"fw-known-bad","msg":"WCH-Link (CH549) RISC-V firmware 2.11 (v31) has a known defect (measured with probe-rs on CH32V103R8T6): download --reset writes the flash and reports success, but the core stays halted (...); a wlink reset starts it; 2.12 works"}
```

### 3.6 exit code

| code | 意味 |
|---|---|
| 0 | 成功 |
| 2 | 引数・使い方(clap) |
| 10 | 入口 device が見つからない(probe / ISP device / DFU / port) |
| 11 | device を開けない(権限、driver binding) |
| 12 | device firmware が要求を満たさない(既知不良版を含む) |
| 13 | device 使用中(lock 取得失敗) |
| 14 | device が一意に解決されない(fail-closed) |
| 15 | device がパスワードを求めたが渡されていない、または違う(`auth-failed`。`ota flash`) |
| 20 | target を特定できない。detail で `target-no-response`(無応答)と `target-not-in-db`(DB に無い `--chip` / 未収載 SKU)を区別する |
| 21 | target が protected(明示 unprotect が必要)。`--unprotect` 無しで読み出し保護に当たった debug probe の `flash` と `isp flash`、保護された code flash の `read` / `verify`、HID bootloader の読み出し保護、RAM loader の書き込み保護で出す |
| 22 | attach 失敗(配線、電源、BOOT)。無応答は 20(`target-no-response`)で区別 |
| 23 | target 曖昧(複数候補 / `--chip` と検出の矛盾) |
| 24 | capability 不足(probe×FW×target×operation で不可)。各コマンドが、その操作に要るものが無いと分かった所で出す |
| 30 | verify 不一致 / blank check 失敗 |
| 40 | 転送/DMI 操作の失敗、または真の transport timeout。JSON `kind` で `transfer-failed` と `transport-timeout` を区別 |
| 41 | probe が固まっており USB 再接続が必要**(予約。発行しない)** |
| 50 | 書けたが target が走っていない(`--confirm-run` 失敗。`ota flash`: 再起動の後に別のスケッチが走っている) |
| 60 | `run`: target が 0 以外で終わった(`target-exit`。target のコードは `result.exit`) |
| 61 | `run`: `--duration` の間に終わりも止まりもしなかった(`run-timeout`) |
| 62 | `run`: semihosting でない理由で止まった(`target-halted`。breakpoint、例外。`result.dpc`) |
| 70 | 内部エラー(bug。report 情報を出す) |
| 71 | 欠番。別の意味では使わない |

10-15 は「経路の入口 device」、20-24 は「target」、30-41 は「転送・検証」、50 は「実行確認」、60-69 は「`run` での target 自身の結果」、70-79 は「tool 自身」。追加は各帯の空き番号のみ使い、欠番(71)は使い回さない。

### 3.7 排他制御と再試行

- **lock**: USB serial(無ければ topology)単位の advisory lock を OS の runtime dir に置く。`--lock-timeout` 待って取れなければ exit 13。異常終了した保持者の stale lock は起動時に回収する。
  - **実装**: `ch32rv-usb::DeviceLock`。`$XDG_RUNTIME_DIR/ch32rv/<key>.lock`(`XDG_RUNTIME_DIR` が無ければ unix では `<temp>/ch32rv-<uid>/`、0700 で利用者ごと。自分の dir でなければ使わない。Windows は `<temp>/ch32rv-locks/`、temp がもともと利用者ごと)に `flock` を取り、probe を使う間だけ保持する。key は probe serial、無ければ bus topology。取れなければ `--lock-timeout` 待って exit 13(`device-busy`)。**stale は flock の性質で自動回収**(保持者が終了すれば OS が解放するので「起動時回収」の別処理は不要)。対象: attach 経路(`Session::attach` = flash/target/dbg/write/monitor dmdata/capabilities/arduino)、`gdb` server、`monitor --source sdi`(`cmd_probe::lock_probe`)。同一プロセスで二重取得しないよう、直接 open 経路(gdb/sdi)は `Session::attach` を経由しない。**`uart`(`monitor --source uart`、`arduino monitor` の uart)は lock を取らない**: LinkE の UART は CDC の別の口で debug の口に触れず、tty は排他で開く。uart を開いたまま同じ probe で flash / gdb を使える。recover・probe list/info・`--repeat` の poll は非対象(read-only か短時間)。
  - **使いたいという印**: lock を待つプロセスと、WCH-Link を自分で開くコマンドは、`<key>.want` の共有 `flock` を持つ(`DeviceLock::want`。コマンドが終われば消える)。しばらく手放せる持ち手は WCH-Link の `auto` の monitor だけで、50 ms ごとにこの印を見て Link を手放し、印が無く lock が空いたらつなぎ直す(§4.5)。ほかの持ち手(実行中のコマンド、gdb、`rtt` の monitor)は今までどおり待たせる。
- **OEP の probe**: 使用中は probe の lock(lease)で決まる。ブローカーが probe を開くとき、他の host の session が lock を持っていれば `--lock-timeout` まで待ち、取れなければ、ブローカーを起動したコマンドは exit 13(`device-busy`)。ブローカーはそのコマンドの `--lock-timeout` と `--timeout` で起動する。
- **別の版の ch32rv のブローカー**: probe のブローカーが別の版の ch32rv のもの(IDE 同梱と PATH のものなど)なら、使用中と同じに扱う。client はそのブローカーと話さず、`--lock-timeout` まで待つ(ブローカーは最後の client が抜けると終わるので、そのあと自分の版のブローカーを起動して続ける)。待っても終わらなければ exit 13(`device-busy`)で、msg に相手の版と PID を出す(`the probe's broker is ch32rv 0.24.0 (pid 1234), not ch32rv 0.25.0, …`)。版を持たない古いブローカーも別の版として扱う。
- **open 再試行**: 挿抜直後は CDC interface が vendor interface より先に見える(実測)。open 失敗は 1 秒間隔で計 3 回まで再試行してから exit する。
- **転送再試行**: chunk 単位の timeout→再試行(既定 3 回)。再試行が起きた事実は NDJSON event(`retry`)に必ず出す。
- **固まり**: 再試行が尽きて probe が応答しないときは、exit 40(`transfer-failed`)で終わる。`USBDEVFS_RESET` は使わない。固まりを見分けて再接続手順(usbipd / 物理挿抜)を示す exit 41(`probe-wedged`)は予約で、出さない。
- **capture(`--capture <file>`)**: `ch32rv-usb::capture`。`main` が `--capture` 時に一度 sink を設定し、`UsbInterface` の全 bulk 転送(cmd EP 0x01/0x81・data EP 0x02/0x82)とbootloaderのHID feature reportをNDJSON 1行ずつ追記する。bulk行は`{seq,t_us,ep,chan(cmd|data),dir(out|in),len,ok,data(hex)}`、HID行は`ep:"feature",chan:"hid"`。先頭に `{"_meta":{"format":1,"unit":"us"}}` と `{"_device":{…}}` を持つ。**bulkの`ep`は生のendpoint番地**(`"0x01"`等)で、こちらが正: 複数の列挙をまたぐsession(`probe firmware update`のIAP modeなど)では`chan`だけで役割が決まらない。行ごとflush(途中クラッシュでもそこまで残る)。flag無しはno-op。HIDを含め`--replay`可能。実機検証: `target info --capture`のGetProbeInfo/SetSpeed/AttachChip、および`boot hid flash --capture`のB803 erase/program/verify/runを記録・再生済み。

## 4. コマンド詳細

### 4.1 書き込み系(top-level、probe 経路)

#### flash

```text
ch32rv flash <FILE>
  --format auto|elf|hex|bin|uf2      既定 auto(magic 判別)
  --at <addr>                        bin 用ロード先(既定: code 領域先頭)
  --erase chip|sector|keep-store|none 既定 keep-store。chip=code flash 全体を先に消す。sector=image が覆う page / sector だけ(image 外を残す)。keep-store=STORE を残し、経路ごとに速い方法を選ぶ(STORE が無ければ sector と同じ)。none=消さない(書くものを必ず消す経路では断る)
  --verify readback|none             既定 readback。none は明示選択
  --preverify                        既に一致していれば erase/program を省略(flash 摩耗回避)
  --reset run|halt|none              既定 run
  --before auto|reset-halt|halt      書く前の止め方。既定 auto
  --confirm-run[=status|pc]          reset run 後の走行確認(既定 pc)。失敗で exit 50
  --sdi on|off                       書込後に SDI print を設定(capability 判定込み)
  --monitor auto|uart|sdi|dmdata|dmseq|rtt|fixture-uart  書込後そのまま monitor へ移行(値は §4.5 の --source と同じ)
  --unprotect                        読み出し保護を外してから書く(§3.5)
  --restore-unwritten                image が覆う page の中の image の外の byte を残す(--erase sector|keep-store)
  --repeat                           target の再接続を検知して連続書込(量産)
```

- **経路ごとに守れないフラグは断る**(exit 24 `capability-unsupported`。何も書く前): ch32rv の RAM loader で書く経路(OEP の probe と、WCH の stub が無い WCH-Link の family: CH32H417 / V407 / X315 など)は、image が触れる page を消し、その page の image の外の byte を残し、全 page を読み戻す。そのため `--erase sector|keep-store`、`--verify readback`、`--restore-unwritten` は受け、`--erase chip` は loader の前に DM で全消去する(下の表)。`--erase none`(loader は書く page を必ず消す)、`--verify none`、`--sdi`、`--monitor` は断る。WCH-Link の loader の経路は `--preverify` も断る(OEP は守る)。OEP の probe はさらに `--reset halt`、`--repeat`(次の target を待つのは WCH-Link 越しだけ)、`--connect-under-reset` と一緒の `--attach-wait` を、つなぐ前に断る。WCH-Link の loader の経路の `--confirm-run` も、reset の後に走っているかを確かめる(走っていなければ exit 50)。DM が答えなくなった石(debug の pin を USB に取る H417 の sketch)は失敗とせず、結果の `running` を null にする。
- **BOOT 領域(system 領域)への書き込み**: image の segment が全部 BOOT 領域の範囲(`0x1FF0_0000`〜)にあれば、工場の bootloader の代わりに自作の bootloader を置く書き込みとして扱う(ELF / ihex は番地のまま、bin は `--at 0x1FFFF000` などで)。鍵は `FLASH_KEYR`・`FLASH_BOOT_MODEKEYR`(`0x40022028`)・`FLASH_MODEKEYR` の順に外す(wch-protocols custom-bootloader.ja.md §2a)。OEP の probe では鍵を外してから RAM loader で書く(V003 の 1,920 B が約 0.7 秒。page ごとの DMI は遅い probe で 21 秒かかった)。WCH-Link と CH32V103 は DM で FLASH controller の page 消去と書き込みを行い、そのたびに鍵を外す。覆う page の image の外の byte は残し、`--verify readback` で読み戻す。対象と範囲: CH32V003(CH641)`0x1FFFF000` の 1,920 B、CH32V00x・CH32X035・CH32L103・CH32V205 `0x1FFF0000` の 3,328 B、CH32V103 は option byte をはさむ 2 つ(`0x1FFFF000` の 2 KiB と `0x1FFFF900` の 1,792 B。書き込みは V103 の fast page(128 B、16 B ずつ buffer に積む)。標準の halfword 書き込みは BOOT 領域に効かず、消した page が 0xFF のまま残った)(`ch32rv_flash::boot_areas`)。**CH32H417 は `0x1FFF0000` の 28 KiB(RM の 2 つの構成の小さいほう)で、消えている 256 B の page にだけ書く**: 覆う page を先に全部読み、同じ中身の page は飛ばし、違う中身の page が 1 つでもあれば何も書かずに断る(exit 24)。消去はしない([core] の試験では page 消去が BOOT 領域に効かず、64 KiB の block 消去は UID と option byte を巻き込むので試していない)。工場の bootloader が消えた石に、別の H417 から `read --range 0x1fff0000+0x2c00` で取った控えを書き戻すためのもの。鍵は `FLASH_KEYR` と `FLASH_MODEKEYR` だけで、CTLR に RM に無い bit 29 を FTPG と一緒に立てる(`0x20010000`、続けて PGSTRT で `0x20210000`。無いと最初の 1 語で WRBSY が下りない)。WCH-Link も OEP も DM で書く(RAM loader は消去するので使わない)。像が消去値(0xFF か 39 e3 の繰り返し)だけなら exit 2(bootloader の無い石や読み出し保護の石から読んだ像。何も書かずに成功と見えるのを防ぐ)。warning `boot-area-rewritten` は出さない(何も失われないため)。OEP の probe の CH32H417QEU6 で、空きの page への書き込み(ほかの 64 KiB は変わらない)・同じ中身の飛ばし・違う中身での断りを、WCH-LinkE で工場の像の飛ばしを確かめた(2026-12-29)。WCH-LinkE で H417 の空きの page に実際に書くことは、実機では確かめていない。CH32V20x・V307・V407・X315 は、BOOT_MODEKEYR を外しても page 消去が効かず(BOOT 領域は変わらない)、fast program が WRBSY のまま終わらなかったので対象にしない。(CH32V205 は以前 `0x1FFF8000` という誤った番地で試して外していた。RM のとおり `0x1FFF0000` に 3,328 B あり、OEP の probe の CH32V205RCT6 で書き込みと読み戻し、0xFF の控えの書き戻しを確かめた(2026-12-10)。)ほかの family は exit 24、範囲の外は exit 2、BOOT 領域とそれ以外の両方を持つ image は exit 2(2 回の `flash` に分ける)。`--erase chip|none`・`--unprotect`・`--preverify`・`--sdi`・`--monitor`・`--repeat` は exit 24、`--confirm-run` は確かめないが断らない。`--reset` は run(system reset)・halt(止めたまま)・none(走らせる)。工場の bootloader は書いた時点で失われるので、warning `boot-area-rewritten` で控えの取り方(`read --range`)を案内する。控えを同じように書けば戻る。OEP の probe で CH32V003F4P6・CH32V006K8U6・CH32X035C8T6・CH32L103C8T6・CH32V103R8T6(前半と後半)、WCH-LinkE で CH32X035F8U6、WCH-Link(CH549)で CH32V103 に、試しの像の書き込み・読み戻しと、工場の像の書き戻しを確かめた(2026-12-01)。ほかの経路: 工場の ISP の Program は code flash の先頭からの offset で書くので BOOT 領域に届かない(そもそも BOOT 領域で走っている)。HID の bootloader(rv003usb)も BOOT 領域で走っていて、ch32rv の `boot hid` は BOOT 領域を書かない。アプリ自身が鍵を外して書く方法(ch32_user_bootloader_flasher、ArduinoCore-CH32RV の BlInstall)は V003 で動く。失敗したときは、`--reset run` なら system reset で FLASH controller を戻す。
- それ以外の書き込み先は code flash だけ。target の上の CRC での照合は持たない。
- ELF/ihex はセグメントの物理アドレスを使い、`--at` は無視して warn(bin のみ有効)。セグメントが DB 上の書込可能領域に収まらなければ実行前に exit 2。
- `--confirm-run=status` は DM の running 状態のみ確認。`=pc` はさらに瞬間 halt→dpc 読取→resume で PC を採取し、flash 領域内かを判定する。リセットの番地(0 か 0x08000000)に居れば 15 ms おきに 4 回まで見直し、ずっと居れば走っていないとする(最初の命令で trap を繰り返す石)。OEP の probe、ブローカーの reset、WCH-Link の loader の経路では、probe が「走っている」と答えた後に、リセットの番地に居続けていないかだけを見る(止められない石は走っているとみなす。debug の端子を使うスケッチのため)。CH32V103 は trap で番地 0 へ戻らないので、この見分けは効かない。SRAM 先頭(`0x2000_0018` 型)で止まっていれば「BOOT ピン疑い」を hint に出す。
- 対応 SKU でも **DB 上 verified でない場合は warn を出して続行**する(「実装済み」と「実機確認済み」の区別)。
- **`--erase` の経路ごとの動き**(`result.flash.scope` は実際の範囲 chip / sector / keep-store / none。keep-store では `result.flash.store` に `address` / `bytes` / `method` を出す):

  | 経路 | chip | sector | keep-store(既定) | none |
  |---|---|---|---|---|
  | WCH-Link + WCH の stub(V003 / V103 / V20x / V30x / X035 / L103) | Link の全消去(`Program 0x01`。LinkE が MER を叩く) | stub が書く page を自分で消す family(V003、V20x、V30x、L103。実測)では ch32rv は消さない。ほかの family(V103 の stub は消さない。測っていない X035 なども同じ扱い)では、書く page を ch32rv が DMI で先に消してから stub で書く。stub は 1 つの連続した範囲を書くので、image の先頭の page から最後の page までの隙間も書かれる | stub が自分で消す family は下の規則で (a) sector と同じ、か (b) 退避 → 全消去 → 書き戻し。ほかの family は sector と同じ(STORE には触れない) | stub が自分で消す family は断る(exit 24。stub は書く page を必ず消す)。ほかの family は消さずに書く |
  | WCH-Link + FLASH controller(stub も loader も無い family) | Link の全消去 | 覆う page を DMI で消してから書く | sector と同じ | 消さずに書く |
  | WCH-Link + ch32rv の loader(V006 / V205 / X315 / V407 / H417、`--programmer loader`) | DM で FLASH_CTLR の MER + STRT(`flash_mass_erase`)の後、loader が書く。MER の無い H417 は 32 KiB の block 消去(用心のため Link の全消去 `Program 0x01` は使わない) | loader が書く page を消す | sector と同じ(STORE は image の外なので触れない) | 断る(loader は書く page を必ず消す) |
  | OEP の probe(loader) | DM の MER。MER の無い H417 は code flash 全体の page(8 KiB)を DM で順に消す(大きさは chip id から DB で引く。分からなければ exit 24) | 同上 | 同上 | 断る |
  | 工場 ISP(`isp flash`。code flash の先頭から始まらない image は断る(exit 24)。`0xa4` は個数だけを取り、必ず先頭から消すので、image の前に居る bootloader(TinyUF2 など)が消えるため。`isp verify`・`boot hid flash` も断る) | `isp erase` と同じ全 sector の消去の後に書く(flash の大きさが分からない chip は exit 24) | image の長さ分の 1 KiB sector(最小 8) | sector と同じ。ただし最小の 8 sector が STORE に届くときは image の分だけ消す | 消さない |
  | UF2(`boot uf2 flash`) | 断る(exit 24) | bootloader が、受けた block の page だけを消す | sector と同じ | 断る |
  | WeAct の IAP(`boot iap flash`) | 断る(exit 24) | 書くスロットを消す | sector と同じ | 断る |
  | ネットワーク(`ota flash`) | 断る(exit 24。走っているスケッチが自分を書き換える) | 空きに置き、再起動のときに書く分だけを消す | sector と同じ | 断る |
  | HID(`boot hid flash`)/ DFU(`boot dfu flash`) | 断る(exit 24。全体を消す手段が無い) | bootloader / device が書く page / block だけを消す | sector と同じ | 断る(必ず消す) |

- **先頭から始まらない像と `--erase chip`**: 像が code flash の先頭から始まらない(UF2 の bootloader の後ろの 0x08004000、WeAct の IAP のスロットなど)なら、probe を開く前に断る(exit 24)。像の前にあり、像を起動する bootloader も消えるため。全部を消したいときは先に `erase --all`。
- **STORE**: ArduinoCore-CH32RV が flash の末尾に置く、リセットをまたいで残す領域。ELF の section `.ch32rv_store`(NOLOAD なので image には入らない)、無ければ記号 `_ch32rv_store_start` / `_ch32rv_store_end` で範囲を知る。**bin / hex / UF2、section も記号も無い ELF、大きさ 0 の STORE は「STORE 無し」**で、keep-store は sector とまったく同じに動く(image の外はすべて残る。`store.method` は `none-present`)。
- **WCH の stub の経路の keep-store の選び方**(stub が自分で消す family): stub は書く page を自分で消し、全消去の直後の flash でだけ速く書く(実測: V307 の 97 KB で全消去 4.0 s、ch32rv が消さないと 14.4 s。V003 の 16 KB で 2.2 s と 3.0 s)。STORE があれば次の 2 つの見積もりを比べ、(a) が大きければ (b) を選ぶ。`--restore-unwritten` のとき、STORE の範囲が書く範囲に重なるとき、像が code flash の先頭から始まらないとき(全消去では前の bootloader も消える)は (a)。
  - (a) ch32rv は消さない(sector と同じ。`method` は `untouched`)。見積もり = 書く page 数 × page の自己消去の時間。
  - (b) STORE を(stub の page に広げた範囲で)高速読み出しで退避 → 全消去 → image を stub で書く → reset-halt して STORE を ch32rv の RAM loader(DMI。`--programmer loader` と同じもの。page ごとに消して書いて読み戻す)で書き戻す → image と STORE の両方を読み戻して照合する(`--verify none` でも STORE は照合する)。退避した中身がすべて消去済みの値(0xff、または family の消去済み word。V20x / V30x は 0xe339)なら書き戻しは省き、`method` は `blank`。書き戻したときは `restored`。2 回目の stub で書き戻すと効かなかった(V307、LinkE 2.22: STORE が消えたまま読めた)ので loader を使う。family に loader の plan が無ければ (a)。見積もり = 1.8 s + STORE 1 KiB あたり 50 ms。
  - page の自己消去の時間: V003 64 B で 3.1 ms、V30x 256 B で 27 ms、V20x 256 B で 19.5 ms、L103 256 B で 13 ms(stub で実測。LinkE 2.22、(sector − chip) / 書いた page 数)。表は `ch32rv_flash::erase_plan`。V003 の 16 KB は (a)(0.8 s)、V307 の 97 KB は (b)(10 s 超)になる。
  - (b) の途中(全消去から STORE の書き戻しまで)で失敗したときに備え、全消去の前に退避した中身を `$XDG_RUNTIME_DIR/ch32rv/store-<chip の UID、無ければ probe の serial>.bin` に置き、エラーの hint に置き場所と書き戻し方(`ch32rv flash --erase sector --at <番地> <ファイル>`)を出す。STORE を書き戻して照合できたら消す。
- **watchdog(IWDG)**: USER の `iwdg=hw` の IWDG は reset のたびに自動で始まり、既定の約 0.4 秒(LSI 40 kHz)で reset する。止められず、reset-halt でも止まらない。WCH の stub が再装填するのはページの消去を待つ間だけなので、全消去の後に書き続けると途中で reset され、`WCH-Link reply 41 01 01 05` で失敗した(V307、84 KB、STORE あり、4 回中 4 回)。そこで書く前(V103 / V20x / V30x の stub、ch32rv の loader、OEP の probe、option bytes の書き込み)に、DBGMCU で halt 中の watchdog を止め、LSI が動いていれば IWDG を prescaler 256・reload 0xFFF(40 kHz で約 26 秒、128 kHz で約 8 秒)にして再装填する。loader は run ごとにも再装填する。次の system reset で既定に戻る(`--reset none` では延びたまま)。V307 で 480 KiB の全消去と書き込みまで通った。DMI でページを消す前(V103)にも同じことをする: 止めるだけだと、スケッチが始めた 0.4 秒の IWDG に消去の途中で reset され、`timed out waiting for the target's debug module` で失敗した(CH549 の Link、1 回おき。対策後は 12 回とも成功)。V103 では、stub の直前にメモリに触ると Link が PROGBUF に置いた命令を壊し、書き込みも照合も通るのに Link が option bytes を書き換える(USER `0xff` → `0x3f`。読み 1 回で起きる。CH549 の Link 2.12)ので、PROGBUF0/1 を取って戻す(`keeping_link_buffer`)。WCH の stub で書く V003 / X035 / L103 は、stub の前に reset-halt しないので `--before halt` のときだけ効く(既定の経路での IWDG は未確認)。
- stub の経路の sector は、stub が自分で消す family では DMI で先に消さない(先に消すのは時間の無駄)。ほかの family では DMI で消し、Link に attach し直してから stub で書く(V103 では、Link が attach で program buffer に入れた命令を Link の消去と stub が使うので、DMI で使った後は attach し直す)。`--restore-unwritten` は、書く範囲の page を DMI で読み、image を重ねて page 全体を stub で書く。
- **`--restore-unwritten`**: 書く範囲の page を先に読み、image を上書きして page 全体を書くので、image が触れない byte の元の値が残る。page 単位の消去が要るので `--erase chip|none` とは使えない(usage error)。消去済みのセルが `0xff` を返す family(profile の `erased_reads_ff`)だけ。V20x / V30x は消去済みが `0xe339e339` で、空きと実データを区別できないので、消す前に断る(capability-unsupported)。
- **reset 原因を消す(RMVF)**: `--reset run` で動かす直前に、RCC_RSTSCKR に RMVF(bit24)を足して書き、reset 原因を消す(読んで足して書く。bit0 は LSION)。番地は CH32H417 が `0x40021028`(INTR の前に PLLCFGR)、ほかの CH32 は `0x40021024`(EVT のヘッダ)。CH32 でない family(CH57x など)では何もしない。WCH-Link・OEP の probe・BOOT 領域のどの書き込みでも行う(`--replay` の再生中は省く。録音はこの手順の前のもの)。PINRSTF で留まる bootloader(UIAPduino の出荷時のものと自作のもの)は、RESET ボタンで入った後、原因が software reset では消えないので、probe の reset の後も bootloader に戻っていた。UIAPduino(8-1)で、NRST で PINRSTF を立て(RSTSCKR = `0x14000000`)、CMD 'B' で bootloader に入れたあと、普通の probe の reset では bootloader のまま、`flash --reset run` ではアプリに戻ることを 3 回とも確かめた(2026-12-02)。
- **書き込める範囲(zero-wait の外)**: 書き込みの窓は、DB が型番の code flash の全体(zero-wait と、その後ろの non-zero-wait)を知っていればそれ、無ければプローブの申告か DB の `flash_bytes`(CH32V20x / V30x / V407 / X315 ではデータシートの表の値 = zero-wait の部分だけ)。全体は ch32-device-data の `parts.csv` の `code_flash_total_bytes` から生成する(CH32V203 は RB が 480 KiB、ほかが 224 KiB、CH32V208 と V30x は 480 KiB(V305FB / GB は 224 KiB)、V407 / V467 は 992 KiB(V407KE は 480 KiB)、X305 / X315 は 480 KiB。データシートの表の注から)。zero-wait と non-zero-wait を分けない family(V003・V006・V103・L103・X035・M030・V205・V203CCT6、H417)は空で、窓は `flash_bytes` のまま。zero-wait の割り振り(V203RB / V208 / V30x の option byte)は全体を変えないので、窓は割り振りに関わらない。ELF の `.ch32rv_far_store`(ArduinoCore-CH32RV の外側の保存領域。NOLOAD、記号 `_ch32rv_far_store_start` / `_end`)は、`--erase sector` では像が重ならない限り触れず、`--erase keep-store` はこれがあると全消去の方を選ばない(全消去は外側も消す)。実機(2026-12-04): WCH-Link で CH32V203RBT6 と CH32V307VCT6 の `0x08070000` に、stub と ch32rv の loader の両方で 256 B を書いて読み戻し、4 KiB の控えを書き戻して一致。OEP の probe(CH32V203C8T6)は、`0x08030000` と `0x08034000` で同じく通った。ただし probe のファームが 0.0.67+537a414 の後の修正を含むこと: それより前のファームの read_block は、progbuf の lw が 1 回のやり取りで終わると決めて確かめずに進み、non-zero-wait の flash の遅い lw が HCLK の低いとき(reset 直後の 8 MHz の HSI)に終わらず fault になった(書いた中身は正しく、別の接続では読めたが、同じ接続の読み戻しで exit 40)。
- **RAM の大きさ(ELF)**: ELF の section のうち、メモリを取るもの(`SHF_ALLOC`。NOLOAD の `.bss` や `.stack` も)で RAM の窓(`0x2000_0000`〜)にあるものの、いちばん上の終わりを、付いている石の RAM の上限と比べ、超えていれば書く前に止める(exit 2、`this image is linked for 8 KiB of RAM (.stack ends at 0x20002000), but this chip (CH32V006F4U6) has at most 4 KiB`)。ArduinoCore-CH32RV はスタックを RAM の末尾に置くので、大きい RAM の型番向けにビルドした像は書けても最初の命令で落ちる(例: 62K / 8K の V006 向けの Blink を 16K / 4K の CH32V006F4U6 に)。確かなときだけ止める: 上限は chip id(`--chip` で絞ったもの)の型番の `sram_bytes`、候補が複数なら候補の最大。option byte で RAM と zero-wait flash を分ける型番は選べる最大(CH32V303 / V305 / V307 の 256 KiB flash の型番は 192 KiB。V203RB / V208 の 64 KiB と V407 / V467 の 200 KiB は DB の値がそのまま最大。EVT の `Link.ld` から)。RAM の割り振りや配置を DB が描いていない family(CH32V317・CH32X315 / X305・RAM が複数の CH32H417)、型番の分からない石、bin / hex / UF2(section が無い)は確かめない。WCH-Link・OEP の probe の `flash` と `run`、`boot hid flash`(bootloader を通して読む chip id で)で確かめる。ISP と DFU は確かめない。
- **書く前の止め方(`--before`)**: 既定の `auto` は、まずその場で止めて、target 自身の USB が今ホストに使われているかを読む。使われていれば `halt`、いなければ `reset-halt` で書く(`-v` で、どちらにしたかと理由を出す)。決め手は石でも板でもなく、書く時点でホストにつながっているかで、同じ板でも USB を抜いていれば reset-halt になる。読み方:
  - USB の周辺: まず RCC のクロック許可(AHBPCENR の bit12。V30x の USBHS は bit11、M030 は bit3、V20x の USBD は APB1PCENR の bit23)を見て、切れていれば使われていないとする。クロックの切れた周辺を読むとバスの残り値が返り、USB を使わないスケッチの V203C8T6 で USBFS が `37 00 09 0a` に見え、列挙済みと取り違えた(2026-12-26)。入っていれば、ホストに列挙されたか(WCH の SIE は制御レジスタ +0 の D+/D- プルアップと host mode でないこと、+3 のアドレスが 0 でない。V20x の USBD は DADDR の EF とアドレス)。V103 の USBHD、V20x の USBFS・USBD、V30x の USBFS・USBHS、L103 の USBFS、X035 / M030 の USBFS(EVT の `*_BASE`)。ほかの family(V205、V407、X315、H417 など)は読まず reset-halt。列挙された周辺は、止めても SIE が自分で NAK を返すので、ホストは何も気づかない(X035 を 15 s 止めて無反応、2026-12-09)。WCH-Link でも、このときは WCH の stub でなく ch32rv の RAM loader で書く(stub は書き始めに X035 を reset し、ホストが抜去を見た)。loader の経路が断るフラグ(`--preverify`、`--erase none` など)があれば stub のまま。
  - ソフト USB(USB の周辺の無い V003 / V006 の rv003usb): 立ち下がりの EXTI 割り込みが有効な線(AFIO の EXTICR でポートを引く)の保留フラグを消し、3 ms 待って立っているか、を 2 回続けて見て、普段 high(low speed の D-)なら、ホストの keep-alive(1 ms ごと)が来ているとみなす。そのときは D- を出力 low にして(SE0)、ホストに抜去と見せてから書く。ソフト USB は止めると答えられず、ホストは 1.5 s で reset を始め、5.5 s でハブの口の電源を切り直した(V006。UIAPduino は reset-halt でも、固定のプルアップのために止まった石の列挙が失敗し約 1 s で電源が切れた)。D- を low に保つと、ホストは抜去とだけ見て、何もしない(20 s 見た)。書き終わりの reset でピンはスケッチに戻り、再接続になる。`--reset none` / `halt`(OEP)ではピンを元の設定に戻す。`--before halt` でも同じく D- を low に保つ。計測: UIAPduino 16 KiB 5.2〜5.3 s を 3 回、WeAct の V006 62 KiB 8.4 s、X035 62 KiB 9.5 s。どれもホストに見えたのは抜去と、書き終わりの再接続だけ。
  - 再生(`--replay`)では読まず reset-halt(録音はこの手順より前)。

  `reset-halt` は reset してリセットベクタで止めてから書く(周辺と、走っている watchdog も初めからになる。halt だけでは、周辺の DMA が RAM の stub / loader を壊した)。`halt` は reset せずに、走っている所で止める。**どちらでも、stub / loader を RAM に置く前に**、クロックの入っている DMA1 / DMA2 の走っているチャネルの EN を落とす(V103 は OEP の reset-halt の後も DMA が動き続ける(AHBPCENR と CFGR が残る)。循環 DMA が RAM の loader を上書きし、V203C8T6 で毎回失敗した、2026-12-26。USB の周辺が持つ DMA は別なので触らない。Ethernet の DMA も止めない。`--reset none` / `halt` では止まったまま)。USB の device である板では、reset で D- が一瞬落ち、host がそれを抜き差しと見る: UIAPduino(8-1、USB の口が電源)では、ハブが止まった石の列挙を約 1 秒繰り返した後、口の電源を切り、書き込みの途中で POR になった([core] が usbmon で確かめた、2026-12-02)。その場で止めるとハブには何も起きない。`halt` では、止まっている間の watchdog を止め(DBGMCU の IWDG_STOP / WWDG_STOP。V003 は CSR `0x7C0` の bit0・1、ほかの CH32 は bit8・9、V103 は `0xE000D000` の bit0・1、M030 は `0xE000D004` の bit1(IWDG が無い)。EVT の dbgmcu。できなくても続ける)、RAM loader を走らせる前に毎回 IWDG_CTLR(`0x40003000`)に `0xAAAA` を書いて再装填する(IWDG_STOP は止まっている間しか効かない。M030 は書かない)。CH32V20x / V30x では、system clock が PLL で HCLK が分周されていなければ HCLK を半分にしてから書く(EVT の FLASH_Program: 120 MHz を超えるときは flash の操作の間 HCLK を半分にし、flash のアクセスクロックを 60 MHz 以下に。reset-halt は 8 MHz の HSI から始まるので要らない)。続く `--reset run` で戻り、`--reset none` / `halt` では半分のまま残る。周辺(DMA など)は動いたままなので、RAM に DMA で書くスケッチには使わない。OEP の probe、WCH-Link の loader と stub の経路で効く。H417 は既定でもその場で止める(上)。書き終わりの `--reset` は変わらない。debug probe の書き込みだけ(ISP や HID の bootloader の経路では使わない)。
- **`--reset none` の注意**: WCH-LinkE は書込の前後で RCC の周辺クロック enable と SysTick を 0 にし、**戻さない**(線上で確認。protocol §7a)。`--reset none` で終えた chip はその状態のままなので、アプリを reset せずに再開すると周辺が動かない。`--reset run`(既定)と `halt` は reset を通るので影響しない。
- **`--preverify`**: 破壊操作の前に image 領域を read して現在値と比較し、**全一致なら erase/program をまるごと省略**(flash cycle と摩耗を節約)。一致時は `preverify: target already matches - skipped`(JSON `skipped:true`・`scope:"none"`・`verified:true`)を出し、**reset 方針だけは適用**(reset run 済みの target をちゃんと走らせる)。不一致なら link 状態を戻して通常の flash に流れる。reset+finish の末尾は `reset_and_finish` に切り出して通常経路と skip 経路で共有。実機検証(L103): 同一 image を再 flash → skip、別 image → 通常書込に流れて反映を確認。
- **`--sdi` / `--monitor` / `--repeat`**: **`--sdi on|off`**: 書込+reset 後に probe の SDI print forwarding を設定(`set_sdi_print_enabled`)。programming は成功済みなので失敗しても flash は失敗させず warning 止まり。**`--monitor <source>`**(値は §4.5 の `--source` と同じ): 書込+reset 後にそのまま monitor session へ移行(Ctrl-C まで、`--duration` でバウンド可)。実装は reset+結果出力の末尾を `finish_flash`(session を値で受けて drop→USB 解放してから monitor が probe を開き直す)に集約し、通常経路・preverify skip 経路の両方から `--sdi`/`--monitor` が効く。**`--repeat`**: `flash` を dispatcher にして `flash_once` をループ。1 台焼く→operator が外す(AttachChip 失敗を poll)→次を挿す(AttachChip 成功を poll)→焼く、を Ctrl-C まで。失敗 board は報告して次へ。実機検証(L103): `--sdi on` が program+設定を完了、`--preverify --monitor dmdata --timeout 4` が skip→dmdata monitor 移行→bound 終了、`--repeat` が #1 を焼いて removal 待ちに入る(remove→insert→再焼きの完全周回は物理 target 交換が要るため未検証)。

#### verify / read / write / erase

```text
ch32rv verify <FILE> [--format ...] [--at ...]                    不一致は exit 30
ch32rv read  (--range <addr>[+len|..end] | --region <r>[+off][+len])
             [-o <file>|-] [--format bin|hex-dump|ihex] [--blank-check]
ch32rv write (<FILE> | hex:<bytes> | word:<u32>) --at <addr|region[+off]>
             [--erase auto|none]                                       上級。RAM/peripheral=DM 直書き、flash=controller の page RMW(--erase auto で消去)。書込後 readback verify(不一致 exit30)。region: code/flash/ram/option。低位 flash alias は物理番地を案内して拒否
ch32rv erase (--all | --region <r> | --range <a>..<b>)                範囲指定は必須(暗黙の全消去をしない)。--all の名は global --chip <SKU> との衝突回避
```

領域名は `code` / `system`(bootloader)/ `option` / `eeprom` / `ram`。minichlink の `flash` / `bootloader` 名は別名として受ける。**`option` は family 依存**(CH32M030 = `0x1FFF_F300`)なので、`read --region option` と `write --at option` は**attach 後に DB の base で解決し直す**(`erase` は option 領域を拒否するので影響なし)。

**WCH-Link での `flash` の書込経路**: 既定は probe へ WCH の flash loader stub を載せて image を流す経路。**stub が無い family では、DB に loader の plan があれば ch32rv の RAM loader で書き**([oep-host.ja.md](oep-host.ja.md) §5。DMI で 1 語ずつ書くより数倍速い。H417 の 64 KiB で 8 秒と 61 秒)、**無ければ検証済み FLASH-controller profile で、下の直接 FLASH controller 経路で page 単位に書く**。page の埋まっていない部分は `0xff` を書く(消去直後の page の値なので stub 経路と同じ結果)。`--restore-unwritten` は program 前に page を合成するので、どの経路でも意味が変わらない。直接 FLASH controller 経路は **stub 経路より遅い**(word ごとに write + BUFLOAD + busy 待ちの DMI 往復が要る)。

**`erase --range` / `--region`**: `--all`(chip 全消去)に加え、**page 単位の部分消去**を持つ。WCH-Link stub の write 経路は部分書き込みを受け付けない(probe が reason 0x55 で拒否)ため、**FLASH controller(0x4002_2000)を DMI 経由で直接叩く**経路を使う(`DebugModule::flash_page_erase` / `flash_program_page`。KEYR/MODEKEYR unlock → FTER/FTPG + STRT/PGSTART → STATR busy 待ち)。消去は page 粒度なので **start と length を page 境界に揃えることを必須**とし(fail-closed。ズレは Usage error + page サイズを提示)、隣接 page を巻き込まない。`--region code[+off[+len]]` は probe 報告の flash サイズから解決。program は family 別に 3 方式(PgStart=V20x/V30x、Buffered=V003/V00x/X035/L103、V103=標準 16bit halfword+commit)。**対応 family: V20x/V30x・V003/CH641(64B)・V00x(256B)・X035/CH643・L103・V103(128B)**。実機検証: V307 で page1 だけ消去し page0(reset vector)/page2 無傷、V003 で 64B page、V103 で 128B page 消去(隣接無傷)、**L103 で 256B page を surgical に消去(先頭 firmware・中間 blank 域とも無傷、program/verify 往復 OK)**。**注意: 消去済みセルの read 値は family 差あり(RM の系統 B=V20x/V30x=`0xe339e339`、系統 A=X035/V003=`0xff`)**ので、erase 完了判定は read でなく controller の STATR(BUSY クリア + WPRERR 無し)で行う。この直接 FLASH controller 経路は flash SW breakpoint(trigger 無し core)と option byte 書き込みの土台にもなっている。

**OEP の probe の `erase --all`**: WCH-Link の chip erase は無いので、Debug Module 越しに FLASH controller の MER + STRT で一度に全消去する(WCH-Link の chip erase と同じ速さ。実機: CH32V006 + ESP32-P4 の OEP probe で 0.23 秒。以前の page を順に消す方法では 128 page で 5 秒以上)。CH32H417(MER が無い)は 32 KiB の block 消去(CTLR.BER、RM §46.2.1。DBMODE では 64 KiB)を code flash 全体に掛ける(実機: 960 KiB で 0.9〜2 秒。以前の page を順に消す方法では約 6 秒)。`flash --erase chip` の DM での全消去(OEP と、WCH の stub が無い WCH-Link の経路)も同じ。

**WCH-Link の `erase --all`・`recover --method unbrick`**: WCH の書き込み stub がある family(V003 / V103 / V20x / V30x / X035 / L103)は Link 自身の全消去(`Program 0x01`)、stub の無い family(V00x / V205 / X315 / V407 / H417 / M030)は OEP と同じく Debug Module 越しに code flash だけを消す。用心のため: CH32H417 の 1 台で BOOT 領域(工場出荷の bootloader。電源投入時はここから起動する)が消えていた。何が消したかは分かっていないが、ch32rv 自身の消去では残ることを確かめてある。BOOT 領域が空の H417 は、probe からの reset の後にしか動かない(BOOT 領域を通らず user 領域から直接起動する石もあり、WeAct LA V2 の CH32H417WEU6 がそうだった。`FLASH_STATR.BOOT_AVA`(bit 12)が 0 で、警告は 1 の石にだけ出す)。引数の無い `recover` が warning `boot-area-empty` で知らせ、別の H417 の控えを `flash --at 0x1FFF0000` で書き戻せる(上の「BOOT 領域への書き込み」)。読み出し保護の解除で石自身が行う全消去は避けられない(H417 の 1 台で、解除の後も BOOT 領域は残っている)。

**`read --blank-check`**: 全部 0xff か、code flash なら DB の消去後の値(`db info` の `erased:`。V20x / V30x / X315 / V407 / H417 は `0xe339e339`)なら空とする。

**読み出し保護されたチップの `read` / `verify`**: code flash(0 番地の alias も)に掛かる範囲は、FLASH_OBR.RDPRT を見て exit 21(`target-protected`)で断る。保護中の code flash は、どこにもエラーが出ないまま消去済みの値で読める(CH32V307VCT6 + WCH-LinkE で `39 e3 39 e3…`、2026-12-24)ので、そのまま通すと中身の無い backup ができ、`--blank-check` は空と答えてしまう。option / RAM / 周辺は今までどおり読む。

#### reset / run / recover

```text
ch32rv reset [--halt] [--dm] [--confirm-run]      既定: reset して実行、detach。**soft reset 後に `ackhavereset` → DMSTATUS → halt なら resume**(probe の reset 単体では attach 由来の halt 要求で hart がリセットベクタに止まる。CH32V00x の DM は `havereset` を ack するまで halt/running bit が固着するので ack が先。V006 実測)。`--halt` は止めたまま終えるが、WCH-LinkE は切り離し(DetachChip)で hart を走らせることがある(CH32V006 で実測)。止めた状態で調べるときは `gdb` を使う
ch32rv run <ELF> [--no-flash] [--source dmdata|dmseq|sdi|rtt]
             [--exit-on semihosting|timeout] [--duration <s>]  target の結果を tool の exit で返す(HIL 用。target が 0 なら 0、それ以外は 60、target のコードは result.exit)。
                                                              出力は debug の経路の source のみ(uart / fixture-uart は monitor)。stdin は target へ
ch32rv recover                                    診断のみ(何も書かない): 状態と推奨を表示
ch32rv recover --method auto                      診断して推奨を適用(各処理の確認プロンプトあり)
ch32rv recover --method power-off|nrst|unprotect|unbrick
             [--chip <family>]                    特殊消去(power-off/nrst)は --chip 必須
             [--image <FILE>]                     OEP の probe の --method nrst だけ。消去の後にこの image を書く。ほかでは exit 24
```

- **`recover` の診断(method 省略)**: 指定 `--speed` で attach し、応答が無ければ low で再試行 → halt → option bytes を 2 回読む → resume。書込は一切しない。状態は `healthy`(保護 off、DB が定義する USER bit が復位値)/ `read-protected`(RDPR≠`0xA5`)/ `option-nonstandard`(DB 定義の USER bit が復位値と違う。違う field 名を表示)/ `option-unreadable`(読めなかった、2 回の読みが不一致、または RDPR・USER の補数が合わない。どれかを `notes` に出す)/ `unreachable`(どの speed でも応答なし)。推奨はそれぞれ なし / `recover --method unprotect` / `target option reset` / `recover --method unprotect`(一律 image へ fallback。読むこと自体に失敗したときは、中身が分からないまま全消去を勧めないよう `manual`)/ `recover --method power-off --chip <family>`(LinkE/LinkW のみ。それ以外の probe では手動の電源サイクル)。low でしか応答しなかった場合はその旨を note に出し、推奨コマンドに `--speed low` を付ける。JSON は `result.state` / `result.recommendation.{action,command}` / `notes` / `caveats`。exit は診断ができれば状態によらず 0。
- **`--method auto`**: 診断の推奨をそのまま実行する(`unprotect` / `option reset` は診断で応答した speed で attach、power-off は `--chip` 必須で確認プロンプト付き)。`healthy` と手動しかない場合は診断結果を出して何もしない。`option reset` は Data0/1 と WRP も工場値(`0xff`)に戻す点に注意(DB が知らない多 bit の USER field は保持)。
- **power-off の注意(診断・auto が表示)**: 名前に反し、WCH-LinkE fw 2.22 はこの消去の間も 3V3 を切らず、RST を pulse していた(target なしの実測、wch-protocols pc-to-link §7)。RST を target の NRST に配線すると確実になる可能性がある。NRST 未配線でも電源は落ちない(RAM の目印が残る。wch-protocols pc-to-link §7)。正常な target なら約 20 ms で halt を取って全消去する。attach で止まった target では halt が取れず `0x00` になるが、その間に電源が落ちないまま reset がかかり(出どころは未確定)、アプリが起動し直してから、次の回で halt を取って消える(推定、pc-to-link §7)。ch32rv が `0x00` のときに繰り返すのはこのため。reset を起こしているのは 0f のコマンドそのもので、待っても AttachChip を繰り返しても target は戻らない(wch-protocols pc-to-link §11)。1 回目の `0x00` の直後は flash を消さないまま AttachChip が通り、hart は halt している(wch-protocols pc-to-link §11)。ch32rv はこれを使って消さずに直す経路を持たない。attach で止まった CH32X035 ではこれで戻ったが、通るかは target の状態による。結果は `read --blank-check` か通常の attach で確かめる。
- **特殊消去(`power-off` / `nrst`)の確認**: probe の応答 status を見て、`0x00`(消えていない)なら最大 3 回まで繰り返す。`0x0f`(CH32X035 で消去を確認した値)が返れば完了、返らなければ warning `special-erase-unconfirmed` を出して `read --blank-check` を案内する(他 family の応答は未記録なので exit は 0)。JSON は `attempts` / `answers` / `confirmed`。
- **止まった書き込みの後始末**: WCH-Link で `flash` / `erase` / `write` を始める前に FLASH_CTLR を読み、前の書き込みが残した消去・書き込みのモードのビット(PG、PER、MER、OBPG、OBER、STRT、FTPG、FTER、BUFLOAD、BUFRST、PGSTART)を下ろす。見つけたら warning `flash-controller-reset`(`flash` と `erase --all`)。理由: DMI でページを消している途中でプロセスが止まると FTER が立ったまま残り、WCH の stub はチップが reset されるまで、どの image も 1 ページ目しか書けない(CH32V003、chip erase でも同じ)。走っていた hart は確かめた後に走らせ直す。
- **CH32X035 の attach 停止**: HPRE の bit 3(CFGR0 bit 7: HCLK /2 や /4)を立てて走る X035 は WCH-LinkE の attach で止まり、以後 no target になる(option bytes は変わらない。wch-protocols `protocols/pc-to-link.ja.md#x035-hpre-stop`)。診断は `--chip` 無しか X035 のとき、`unreachable` の note でこれを挙げる。復旧は power-off。
- DB に復位値の無い USER の bit(Reserved、V407 などの `RAM_CODE_MOD`)が 0 なら、状態は変えずに注記(`notes`)で伝える。別のチップ向けの像が option bytes を書き換えた跡は、ここにしか出ないことがある。正常でも 0 の型番があるので、判定はしない。
- 診断が見ない brick: `RST_MODE` 等の**多 bit USER field は DB に無い**ため `option-nonstandard` として検出できない(CH32X035 の `RST_MODE=00` で PA21 を外部 reset にして保持され attach 不能になった例は `unreachable` 扱い)。reset 直後/電源投入直後に attach して消去せずに option を直す経路(第 2 段)は、**host が自分で窓を作ることは WCH-LinkE(fw 2.22)ではできない**(wch-protocols pc-to-link §7): 応答しない target に halt を取るまで食い下がるのは特殊消去の中だけで(その中で flash は消える)、`probe power 3v3 off` は target の電源を切らず、AttachChip が成功していないと DmiOp は target に届かない(`0xffffffff` / status 3)。なお特殊消去は「電源を入れ直した直後の起動の窓」を使っているのではない。電源は一度も落ちず(pc-to-link §7 の RAM の目印)、正常な target は reset もされない。ただし wch-protocols pc-to-link §11 のとおり、止まった X035 では 1 回目の特殊消去(`0x00`、消えない)が target を reset し、その直後の AttachChip が flash を消さないまま通る。ch32rv はこれを使う経路を持たない。それ以外で消さずに直すには、NRST の配線か、host が target の電源を切れる配線が要る(OEP probe など)。

- **`recover` の option 書込**: `unprotect` と `unbrick` の保護解除は、**現在の option bytes を読んで RDPR だけ `0xA5` に差し替える**(他の byte は一切変えない)。読めない/補数が整合しない場合のみ一律 image(RDPR off + `0xff`)へ fallback し、警告を出す。保護解除が SRAM 分割や NRST の機能を書き換えないための措置。
- `recover` の method は別 operation として固定する: `power-off`(給電断 erase)、`nrst`(RST ピン erase。配線要件を事前表示)、`unprotect`(RDP 解除 = 全消去。確認プロンプト)、`unbrick`(電源サイクル + DM 連打 + option 工場値 + 全消去。minichlink 手順の移植)。 OEP の probe の `unbrick` は、フラッシュの先頭が例外になって LOCKUP の reset を繰り返すチップ用: ndmreset の間も後も DMCONTROL の haltreq を下ろさず(下ろすと次の reset で走り出す。`DebugModule` はほかの hart を探すときに下ろすので `HeldHalt` で包む)、保護を外すか code flash の全ページを DMI で消し、reset してから空かどうかを読む。loader は使わない(空の H417 は boot ROM が走って FLASH のキーを先に使い、解錠できなくなる。実測 2026-12-24)。
- attach 手段としての connect-under-reset は recover ではなく global `--connect-under-reset`。

### 4.2 probe

```text
ch32rv probe list [--watch]                       --json に selector 全 key、Windows は interface ごとの bound driver 名。
                                                  各行に kind(wchlink / oep)。OEP の USB の probe は USB の記述子だけから出し、開かない
                                                  (serial = unit id)。USB の同一性の無い UART bridge の OEP の probe は出さない。
                                                  表の列は中身の幅に合わせる。
                                                  先頭の列 ADDRESS(JSON `address`)はそのまま --probe に渡せる住所: WCH-Link は
                                                  wchlink://<serial>(serial が無ければ wchlink://usb-<bus>-<ports>)、OEP は oep://<unit id>。
                                                  並びは種類(WCH-Link、USB の OEP、ネットワークの OEP)→ USB の位置を数として比べた順
                                                  (ネットワークは unit id 順)。OEP の FIRMWARE は fn 0 の describe を lock 無しで短く読む
                                                  (ブローカーがあればその link、無ければ serial port を短く開く。読めなければ -)
ch32rv probe info [--probe <sel>]                 型番/HW/FW 版(raw・正規・WCH 表記)/mode/serial/interface 構成/使用中。
                                                  OEP の probe(`oep://<probe>`、OEP の serial port)は、lock 無しで fn 0 の describe
                                                  (firmware、model、unit id、chip、max_op_ms)、interface の一覧、ラベルの口を出す
ch32rv probe power <3v3|5v> <on|off>
ch32rv probe power cycle [--off-ms 300]
ch32rv probe mode get
ch32rv probe mode set <riscv|dap> [--yes]
ch32rv probe firmware info                        版(0 埋めしない "2.22"、WCH 表記 v42、raw 0216)、variant、mode、既知不良の判定(ch32-device-data の `index/link_firmware_issues.csv` から生成した表を variant・mode・版で照合。hash では照合しない。probe が mode を返さないときは mode を問わず当てる。文面(warning `fw-known-bad` の msg、`known_bad_reason`)は表の symptom と works_in から作り、約束しない)
ch32rv probe firmware check [--min <ver>]         CI 用。不良版・版不足なら exit 12(実機: LinkE 2.22 は --min 2.20 通過/2.30 で exit12、CH549 2.12 は --min 2.20 で exit12)
ch32rv probe firmware update --image <FILE> [--yes]  IAP 経由で probe 自身の firmware を書換(実機: LinkE 2.22 ⇔ 2.13 を相互に更新し版を確認)
ch32rv probe firmware exit-iap                     IAP mode の probe を、何も書かずに今入っている app で起動させる
```

- **`probe power` は target の電源を切れないことがある**: WCH-LinkE fw 2.22 は `3v3 off` / `5v off` を受理する(rc 0)が、LinkE から給電している CH32L103 / V203 / V003 / X035 で、off の間も target は走り続けた(UART が途切れず、X035 は loop counter も連続。wch-protocols pc-to-link §7)。**回り込みではなく、出力がそもそも切れていない**: target をつながない LinkE の 3V3 を ADC で測ると、`3v3 off`(`0a`)の後も `5v off`(`0c`)の後も 3.24 V のままだった(最小 3.1 V、pc-to-link §7)。`probe power` は off / cycle のたびに warning `power-off-unverified` を出す。特殊消去の中でも 3V3 は切れず、RST が pulse する(pc-to-link §7。§4.3)。RST 未配線のとき、正常な target は特殊消去で reset されない(havereset なし、RAM の目印が残る。pc-to-link §7)。attach で止まった target では、電源が落ちないまま reset がかかる(出どころは未確定)。
- firmware 版は **raw byte・正規化表記(2.12)・WCH 表記(v32)を常に併記**し、比較は正規化値で行う(表記系の混同と probe-rs の版比較バグを構造的に避ける)。
- `firmware update` は IAP mode(`4348:55e0`)への遷移・書込・再 enumeration 待ち・版確認までを 1 操作にする(protocol は wch-protocols `protocols/pc-to-link.ja.md#iap`)。**既に IAP に滞留した個体はそのまま書ける**(entry 不要)ので、中断した更新の復旧経路が同じコマンドになる。image は同梱しない(user-supplied)。
- **image は同梱しない**。WCH の [WCH-LinkUtility](https://www.wch.cn/downloads/WCH-LinkUtility_ZIP.html)(**中文サイトのみ**。英語サイトの同名ページは開いても内容が出ない)を展開した `Firmware_Link/` に平文で入っている(WCH-LinkE = `FIRMWARE_CH32V305.bin`)。MounRiver Studio 同梱版でも同じ。`--help`・エラー hint からもこの入手先を案内する。
- **IAP entry は不揮発**: probe を IAP に入れると、app が無傷でも電源再投入では戻らない(protocol §6.1)。抜けるのは終了 frame だけなので、`firmware exit-iap` を脱出口として持つ。中断した更新は `firmware update` の再実行でそのまま復旧する(どの時点で切れても IAP に残る)。
- image は渡された時点で検査する: **BL 付き `*_APP_IAP.bin` は拒否**(外部書込機用。IAP に流すと app 領域に BL を書く)、非 RISC-V image は拒否、版は image 内の `bcdDevice` から読む。
- **image の型番は sha256 で照合する**。WCH-LinkUtility が配る image を ch32-device-data の `index/link_firmware.csv` から `cargo xtask db-gen` が `crates/target/generated/link_firmware.csv` に作り、image の sha256 で引く。表の語彙:
  - `device`: probe の製品名(`WCH-LinkE` / `WCH-Link`(CH549)/ `WCH-LinkW` / `WCH-DAPLink`)。probe の variant と照らす(`linke` = `WCH-LinkE` など。対応は `crates/target/src/link_variant.rs` の 1 か所)。
  - `mode`: CH549 の WCH-Link の image だけが持つ `RISC-V` / `ARM`。ほかの型番は空(1 本で両方)。CH549 はこのコマンドで更新しないので照合には使わない。
  - `role`: `application` = `FIRMWARE_*.bin`(application だけ。IAP 経路で書くのはこれ)、`with-bootloader` = `*APP_IAP*.bin`(IAP bootloader の後に application。外部書込機用)。
  - `version`: その image で probe が返す版。

  | image | 結果 |
  |---|---|
  | 表にあり `role` = `with-bootloader` | 拒否(exit 2)。hint に同じ型番の `FIRMWARE_*.bin`。`--dry-run` でも拒否 |
  | 表にあり `application`、`device` が probe と一致 | 警告なしで書く |
  | 表にあり `application`、`device` が probe と違う | 拒否(exit 2)。hint にその probe の `FIRMWARE_*.bin` |
  | 表にない(版違い・手製の image) | warning `image-model-unverified` を出して書く |
  | probe が IAP mode に居る(型番を返さない) | 型番は照合できないので warning `image-model-unverified`(表にあれば、どの型番の image かを書く) |

  `--dry-run` と `--json` の `result.image` は `sha256` と `known`(表の行。無ければ `null`)を出す。上書きの flag は無い。
- 対応 probe: WCH-LinkE / LinkW / LinkS / CH549 の WCH-Link を型番として区別し、非対応 operation は capability で事前に弾く。互換 probe(funprog HID / NHC-Link042 / ardulink)は扱わない(rv003usb 系の HID bootloader は `boot hid`)。

### 4.3 target

```text
ch32rv target list [--identify [oep|all]]         target に届く場所の一覧。列と並びは probe list と同じ先頭(ADDRESS、MODE、
                                                  TOPOLOGY、MODEL。種類 → USB の位置)に、チップの列(CHIP、CHIP ID、UID、
                                                  FLASH、SRAM)が続く。WCH-Link、USB の OEP の口(ラベルを lock 無しで短く読む)、
                                                  ネットワークの OEP、CH32RV のアプリ、ISP / HID の bootloader。既定では何も
                                                  attach しない。`--identify` は OEP の口に止めずに attach し、子 process の
                                                  `target info` でチップの列を埋める(列は変わらない。読めなければ短い理由、
                                                  全文は JSON)。`--identify all` は WCH-Link も attach する(target を止め、
                                                  clock を変える)。CH32RV のアプリ(USB の serial がチップの UID)は、同じ UID を読んだデバッグの場所があれば、そのチップの列を出す(JSON は `runs_on` にその場所)。ADDRESS はそのまま --probe に渡せる
ch32rv target info                                chip ID/family/SKU 候補(根拠付き)/UID/flash size/保護状態/option 要約/verified

ch32rv target option get                          option bytes を key ごとに値の語と生の値で表示
ch32rv target option set <key>=<value>...         例: stop-reset=on reset-pin=off can-bus-off=mode2
ch32rv target option reset                        工場出荷値
ch32rv target option write-raw <hex> [--yes]      生値(expert)
ch32rv target protect <on|off> [--yes]            off は全消去を伴う旨を明示
```

WCH-Link の `target info` は未登録チップでも接続成功とDB照合結果を分けて表示する。
`connected (unregistered)` は、応答を取得したがDBにIDが無い状態。そのときも、IDの系列を表す桁(上位12ビット)がDBにあれば、familyはそこから決まる(どの2つのfamilyも同じ値を持たない。単体テストで固定)。型番と容量は推測しない(warning `sku-unknown`)。`--chip` が、その系列でIDの分かっていない型番(CH32M007K8U7など)なら、その型番として扱う。JSONの `result` に
`connection` (`connected`)、`identification` (`identified` / `ambiguous` / `unregistered`)、
生の `family_byte` とその WCH-Link での名前 `link_family`(`CH32H4`、`CH32V30x` など。表に無ければ null)、`silicon_revision`、DB由来の `sram_bytes` (未解決時null) を出す。封筒の `target.family` は、どの経路でも chip id から device DB で引いた family 名(`CH32H417`、`CH32V307` など。OEP と同じ。系列の桁も DB に無い chip id だけ `link_family` の名前)。0.63.0 までは WCH-Link 経由で family byte の名前を出していた。
既存の `target.chip_id` / `uid` / `flash_bytes` も取得できたものは未登録時に残す。
収載前のデータは暫定overlayに隔離し、`target.provisional` と警告で明示する。
容量欄が0または消去済みパターン (`0xffff` / `0xe339`) なら、一意に解決したSKUのDB容量を使い、
未解決なら容量はnullとする。`result.flash_capacity_raw` は生のKiB欄をhexで残し、
`flash_capacity_source` (`probe` / `db` / `unavailable`) で出所を示す。X315のDB容量192 KiBは
ゼロウェイト領域で、総Flash480 KiB (192 + 288)とは区別する。

- **option bytes の語彙(`target option set` と `isp config set` で同じ)**。USER byte の option は WCH の EVT の `FLASH_UserOptionByteConfig` の定数の名前で書き、極性は値の語が持つ(bit の値を書かない)。family が持たない key は usage error(exit 2)で、hint にその family の key を全部出す。**USER の意味名・値の語・EVT の定数は手書きせず、ch32-device-data の `index/option_byte_fields` の `option` / `evt_argument` / `evt_values` 列から `cargo xtask db-gen` が作る**(`crates/target/generated/option_fields.csv`。`option` の無い field だけが `user.<field>`)。

  | key | 値 | EVT の定数(USER の bit) | 極性 |
  |---|---|---|---|
  | `read-protect` | `on` / `off` | (RDPR。`off` = `0xA5`) | `on` は RDPR を `0xA5` 以外にする(debug 線は `0xFF`、ISP は `0x00`)。状態が変わるときだけ書く |
  | `write-protect` | `<mask>`(u32) | `FLASH_EnableWriteProtection` の `FLASH_WRProt_Pages*`(WRPR0–3) | 立った bit の sector(群)を保護(DB の WRPR の行の `evt_values` = `1=protected`。違えば db-gen が止まる)。WRPR はその反転で、`get` の `raw` は WRPR の値 |
  | `data0` / `data1` | `<byte>`(10 進か `0x`) | (Data0 / Data1) | — |
  | `iwdg` | `sw` / `hw` | `OB_IWDG_SW` / `OB_IWDG_HW`(bit 0) | `sw` = 1 |
  | `stop-reset` | `on` / `off` | `OB_STOP_RST` / `OB_STOP_NoRST`(bit 1) | `on`(STOP で reset)= 0 |
  | `standby-reset` | `on` / `off` | `OB_STDBY_RST` / `OB_STDBY_NoRST`(bit 2) | `on`(STANDBY で reset)= 0 |
  | `reset-pin` | `off` / `12ms` / `1ms` / `128us` | `OB_RST_NoEN` / `OB_RST_EN_DT12ms` / `_DT1ms` / `_DT128us`(bit 4:3) | `off`(NRST を使わない)= 11b、`12ms` = 10b、`1ms` = 01b、`128us` = 00b |
  | `reset-pin`(CH32M030) | `off` / `1ms` / `512us` / `128us` | `OB_RST_NoEN` / `OB_RST_EN_DT1ms` / `_DT512us` / `_DT128us`(bit 4:3) | 11b / 10b / 01b / 00b |
  | `reset-pin`(CH32X315) | `off` / `on` | `OB_RST_NoEN` / `OB_RST_EN`(bit 3) | `off` = 1 |
  | `reset-pin-select`(CH32M030) | `pa15` / `pc0` | `OB_RST_PIN_PA15` / `OB_RST_PIN_PC0`(bit 5、RST_PIN_SEL) | `pa15` = 1 |
  | `over-voltage`(CH32M030) | `on` / `off` | `OB_OV_CFG_EN` / `OB_OV_CFG_NoEN`(bit 7、OV_CFG) | `off` = 1 |
  | `start-mode`(V003 / V006 / X315) | `boot` / `user` | `OB_PowerON_Start_Mode_BOOT` / `_USER`(V003 / V006 は bit 5 START_MODE、X315 は bit 4 START_MD) | `boot` = 1 |
  | `can-bus-off`(L103 / V205) | `mode1` / `mode2` | `OB_CAN_BusOff_MODE1` / `_MODE2`(bit 5、CFGCANM) | `mode1` = 1 |
  | `ram-split`(V407) | `mod1` / `mod0` | `OB_RAM_CODE_MOD1` / `_MOD0`(bit 6、RAM_CODE_MOD) | `mod1` = 1 |
  | `usbfs-download`(H417) | `on` / `off` | `OB_USBFSDL_EN` / `_NoEN`(bit 6、USBFSDLEN) | `on` = 1 |
  | `usbhs-download`(X315) | `on` / `off` | `OB_USBHSDL_EN` / `_NoEN`(bit 6、USBHSDLEN) | `on` = 1 |
  | `usart-download`(H417 / X315) | `on` / `off` | `OB_USARTDL_EN` / `_NoEN`(bit 7、USARTDLEN) | `on` = 1 |
  | `user.<RM の field 名>` | bit の値(`0`〜) | DB に `option` の無い USER の field(DB の `option_fields`。いまは V103 の `PORCTR` だけ) | 変換しない(生の bit の値) |

- **値の語の規則**(db-gen が `evt_values` の定数から作る。手で付けない): その option の全部の定数に共通する、`_` で終わるいちばん長い頭(ふつうは引数名 + `_`。`OB_RST_`、`OB_PowerON_Start_Mode_`、`OB_CAN_BusOff_`、`OB_RAM_CODE_`)を除き、残りが `RST` / `EN` なら `on`、`NoRST` / `NoEN` なら `off`、`EN_DT<時間>` なら `<時間>`、それ以外は小文字にして `_` を `-` にする(`OB_IWDG_SW` → `sw`、`OB_RST_EN_DT512us` → `512us`、`OB_RST_PIN_PA15` → `pa15`、`OB_RAM_CODE_MOD1` → `mod1`)。field の値ごとにちょうど 1 つの語が付かない・語が重なる・その形にならない定数があれば db-gen が止まる。
- family ごとの意味名(DB の `option` 列。EVT の各 `*_flash.c` の `FLASH_UserOptionByteConfig` の引数): V103 / V20x / V307 = `iwdg` `stop-reset` `standby-reset`。V407 = その 3 つ + `ram-split`。L103 / V205 = その 3 つ + `can-bus-off`。X035 = その 3 つ + `reset-pin`。V003 / V006 = `iwdg` `standby-reset` `reset-pin` `start-mode`(`stop-reset` は無い)。M030 = `stop-reset` `standby-reset` `reset-pin` `reset-pin-select` `over-voltage`(`iwdg` は無い)。X315 = `iwdg` `reset-pin` `start-mode` `usbhs-download` `usart-download`。H417 = `iwdg` `usbfs-download` `usart-download`。
- `user.<field>` は `option` の無い field だけに使う(いまは V103 の `user.PORCTR`)。意味名のある bit を `user.STOPRST` / `user.CFGCANM` や素の `STOPRST` で書くと、意味名での書き方(値の語と EVT の定数)を示して usage error。DB が復位値を持たない意味名の field(V006 の RST_MODE、V407 の RAM_CODE_MOD)も同じ。field 名の大小文字は区別しない。
- 資料の食い違いは ch32-device-data の `index/conflicts.csv` で見る(`table` = `option_byte_fields` の行。`field` が争点の列)。**`field` が `bits` か `default`(書く値そのもの)、または空(争点の列を 1 つに決められない)の行があれば db-gen が止まり**、family・subject・残した値・異議の値を出す(ch32-device-data に解決を頼む)。`field` が `field`(field 名の綴りだけ。いまは M030 の RST_MODE、V003 / V205 の IWDG で、RM の中国語版と英語版の綴り違い。bit の位置と `option` / `evt_*` 列は一致)の行では止まらず、その行はほかの行と同じに使う。db-gen は `option_byte_fields` の `confidence` を読まない。
- `get` は 2 つのコマンドで同じ形(`docs/contract/commands.schema.json` の `option_bytes`): `family`、`db_family`、`raw`(読んだ byte の hex。debug 線は補数込み 16 byte、ISP は config 12 byte)、`read_protected`、`write_protected`、`options`。`options` は `set` が受ける key ごとに `{"value": "<値の語>", "raw": <生の値>}`(例 `"stop-reset": {"value": "on", "raw": 0}`、`"user.PORCTR": {"value": "1", "raw": 1}`)。`value` はそのまま `set` に渡せる。文字の出力も `key=value` を 1 行ずつ出す。USER の配置を知らない family は `read-protect` / `write-protect` / `data0` / `data1` だけを出し、`warning[option-decode-interim]`。
- `target option set` は現在値を読み → 指定の field だけ変え → **補数を全部計算し直し** → 直接 FLASH controller 経路(§4.1 の `erase --range`)で erase+program → reset してから read-back で照合(違えば exit 30)。今の値の読み・書き込み・照合は、どれも target をリセットベクタで止めてから行う(WCH-Link は DM の ndmreset と haltreq、OEP は probe の halt-at-reset)。走っているプログラムを止めて読むと、D- を Low にするスケッチの UIAPduino では SWIO の読みが化けた(data0 の 0xff が 0xf7 / 0xd7。値そのものは変わっていない)。その値を残す値として書き戻すところだったうえ、以前は reset の後 50 ms 走らせてから照合していたので、正しい書き込みを `verify-mismatch` と報告した(2026-12-02)。reset 直後ならプログラムは走っておらず、ピンとクロックも初期状態。照合が止めた状態で一致しなければ、system reset・50 ms・halt の後にもう一度読む(WCH-Link の ndmreset では CH32V103 が古い option を読み続けた)。CH32H417 と止められないときは、初めから halt だけ / system reset の順にする。`target option get` は reset せずに読む。V003(8-1 の UIAPduino と V003F4P6、OEP)、V103(OEP と WCH-Link(CH549))、V20x(WCH-Link)で、data0 / data1 の書き換え、data1 だけの書き換え、元への戻しを確かめた。反映は system reset 後。変更は必ず確認する(`--yes`)。**保護中の `read-protect=off` は全消去、`read-protect=on` は読めなくなる**旨を確認文に出す。実機(L103、意味名にする前の RM 名の経路): STOPRST の bit を 0 にして USER `0xff→0xfd`(補数 `00→02`)、read-back で反映、1 に戻して復元。
- 「未対応 SKU」と「DB に無い SKU」は JSON で区別する(exit 20 の detail)。
- `option get` は option bytes(DB の base から 16 byte)を DMI で読む(読み取り専用)。実機: V203 / V307 / V003 / X035 で RDPR=`0xA5`(保護なし)と補数の整合を確認。
- **option 書込 `write-raw` / `reset` / `protect`**: option-byte programming を `DebugModule::flash_program_option_bytes`(minichlink の option 経路から転記)で実装。手順: FLASH_KEYR + OBKEYR(`0x4002_2008`=STM32F1 系 OPTKEYR)+ MODEKEYR unlock → CTLR の OPTER+OPTWRE+STRT で **全 option byte 消去** → 8 halfword を OPTPG+OPTWRE+STRT で書込(value+complement をそのまま。complement は呼び出し側責任)。**RDPR(halfword0)を最初に書く**ことで消去〜再書込の read-protect 窓を最小化。反映は system reset 後。**verify は soft reset を挟んでから read-back する**: V103 は option 領域を reset まで書込前の像で読み続けるため、直後に読むと**書けているのに `verify-mismatch`(exit 30)**を返す(CH549 Link + V103 で実測)。`option get` と同じ 16 byte レイアウト。**`write-raw <hex>`**(expert、16 byte)は RDPR≠`0xA5` なら「読み出し保護 ON になる」警告して `--yes` 必須。**`reset`** は「工場デフォルト」を**一律 `0xff` で作らない**: 現在値を読み、**DB が定義する USER bit だけ RM の復位値へ戻し、DB が知らない bit は現在値を保つ**。Data/WRP は `0xff` にクリア。理由は実測(2026-09-06): 出荷値は V003=`0xf7`(`RST_MODE`=`10b`)・V20x=`0x3f`・V307=`0xbf`(`RAM_CODE_MOD` は個体差)で、**`0xff` を書くと NRST の機能や SRAM/flash 分割が変わる**。**`protect on|off`** は現在値を読んで RDPR のみ変更(on=`0xFF`、off=`0xA5`)、他 byte 保持。**`off` は全 flash mass erase を伴う**旨・**`on` は読めなくなる**旨を明示し `--yes`/確認必須。既に目的状態なら no-op。**OB base は DB 由来**: `option_bytes.csv` の family 別 base を生成 DB 経由で引く。**共通番地ではない**(CH32M030 = `0x1FFF_F300`)ため決め打ちせず、**DB に無い family は fail-closed**(capability-unsupported。推測して別番地を読み書きしない)。読み(`option get`)・書き(`write-raw`/`reset`/`set`/`protect`)・`recover` の RDPR 判定と工場値書込のすべてがこの base を使う。なお DB は L103/M030/V006/V205/X035 の option 書込を fast page(FTPG)手順に分類しているが、**本実装の half-word(OPTPG)経路は L103 実機で動作確認済み**なので分類では gate せず、未検証の FTPG 分類 family でのみ警告を出す。実機検証(L103): `write-raw` に現在値を round-trip 書込 → 不変・RDPR=`0xA5` 維持・flash 無傷・走行復帰、`reset` も同様、fail-closed(bad length / RDP-danger without --yes / protect off 既off の no-op / protect on without --yes 拒否)。`protect on/off` の実トグルは破壊的(on=保護・off=全消去)のため実機未トグル(primitive は round-trip で検証済み)。programming 失敗時は option が消去済み=read-protect の可能性を error に明示し `recover` を案内。

### 4.4 dbg

```text
ch32rv dbg halt [--reset]     ch32rv dbg resume [--all]     ch32rv dbg step [N]
ch32rv dbg regs                                     GPR + pc(dpc)一括
ch32rv dbg reg read|write <x1..x31|pc|csr:<addr>> [<value>]
ch32rv dbg dmi read|write <addr> [<value>]          DM レジスタ直接(expert)
```

- **`dbg reg` / `dbg dmi`**: `dbg reg read|write` / `dbg dmi read|write`(cmd_dbg.rs)。`reg` 名は `x0..x31`/`pc`/`dpc`/`csr:<addr>`/CSR 別名(misa/mstatus/mcause/mepc/mtval/dcsr/mvendorid/marchid)、アクセス時に halt。`dmi` は DtmAccess の生 DM レジスタ read/write(例 0x11 DMSTATUS、0x10 DMCONTROL)。実機(L103): `dbg reg read misa`=0x40901105(`csr:0x301` と一致)、`dbg dmi read 0x11`=0x00000382/`0x10`=0x80000001。write は expert(走行中プログラムを乱す)。パースは単体テスト。

### 4.5 monitor

```text
ch32rv monitor [--source auto|uart|sdi|dmdata|dmseq|rtt|fixture-uart|hid]
  --source 省略時: WCH-Link では uart、OEP の probe では target の console(dmseq)
  --port <serial port の path>   省略時は --probe の probe の CDC。--probe 無しで --port だけなら、probe の数によらずその port を開く
         hid では VID:PID か HID のパス(省略時は usage page 0xFF32 / usage 0x52 の 1 台)
  --baud 115200      uart と fixture-uart の速さ。ほかの source には当てはまらない
ch32rv monitor list [--json]                        候補 port と役割(uart/sdi)の対応
ch32rv monitor sdi <on|off>
```

- **`hid`(HID シリアル)**: probe を通さず、board 自身の USB の HID feature 報告(64 byte)でフレームを運ぶシリアル。
  ArduinoCore-CH32RV の SerialSoftUSB(V003 などのソフトの USB)が出す。device の中がソフトの USB か USB の周辺かは
  host からは関係なく、usage page `0xFF32` / usage `0x52` を持つ HID を相手にする(VID:PID はスケッチが決めるので
  使わない)。フレームの配置は ArduinoCore-CH32RV の docs/hid-serial.ja.md(「HID シリアル(約束事)」)。1 回の poll は
  SET(host のフレームと ack)の後に GET。hidraw を開けない Linux(udev の規則を入れていない)では、USB ノードから HID の
  interface をカーネルから外して class の制御要求で送る(USB ノードの権限は要る)。終わると戻す: この経路では Ctrl-C /
  SIGTERM もループを終えるだけにして、戻してから exit 0 で終わる(プロセスが殺されると hidraw が無いまま残り、挿し直す
  まで次の monitor が見つけられない)。stdin は device へ。
  `--port` で機器を決め打ちできる: `ch32rv-hid://<位置>`(`monitor list` と IDE の port の住所)か `topology:<位置>` はその USB の位置の HID シリアル、`VID:PID`、hidapi の示すパス(`/dev/hidraw3` など)。0.52.0 までは `ch32rv-hid://` も hidapi のパスとして探し、必ず見つからなかった([core] の報告。IDE の monitor は位置で開くので出ていた)。
  `CH32RV_HID_STATS` で poll と失敗の数・一番遅かった SET / GET・50 ms 以上かかった回数、`CH32RV_HID_TRACE` で SET / GET ごとの開始時刻(開いてからの ms)・所要時間・フレーム(失敗なら OS のエラーの文)を stderr に出す。実測(2026-12-02、UIAPduino、
  ArduinoCore-CH32RV の SoftUsbEcho、ハブの TT の先): 20000 byte の往復が、USB ノード経由で 8 回とも一致・片方向
  10.2〜15.1 KB/s、hidraw 経由(udev の規則を入れた後)で 5 回とも一致・9.7〜13.8 KB/s(ArduinoCore-CH32RV の pyusb の
  試験の host は 13〜15 KB/s)。`arduino monitor` の port には出さない。
- **入力**: `uart` / `dmdata` / `dmseq` / `rtt` / `hid` は stdin を target へ流す(端末なら行入力、pipe なら EOF で送信終了)。`sdi` は受信のみ。
- **出力**: stdout へ生 byte。`--json` 時は §3.5 の `output` event(stderr)。
- **終了**: Ctrl-C か `--duration`。device 喪失(CDC の EOF / DMI 失敗)は exit 0 ではなく 10 / 40 で終わる(wrapper が再起動を判断できるように)。再 enumeration の追従は持たない。
- **attach は target のクロックを変える**: WCH-Link の AttachChip は、**CH32L103 / V20x / V30x / X035 では**クロックを系統ごとの決まった設定に組み直し、**元に戻さない**(L103 / V20x / V30x は PLL の設定へ、X035 は AHB の分周を外して flash の wait を 2 に。L103 / V203 / X035 は線上で、V307 は target 自身に UART で報告させた試験で確認し、L103 / V203 / V307 ではアプリの UART が実際に化けた。**V003 は RCC に触れない**。その他の family は未観測。protocol §7a)。`dmdata` / `dmseq` / `rtt` / `sdi` はどれも attach を通るので、観測中の firmware は **次の reset まで probe のクロックで走る**(UART の baud・タイマ・PWM がずれる。V20x / V30x で HSE + PREDIV / PLL2 を使う firmware は PLL の入力も変わる)。元の値は AttachChip の中で上書きされるので ch32rv は戻せない。monitor は開始時に、**全 target で** warning `attach-reclocks-target` を「クロックが変わっている可能性がある」という形で出す(family ごとの全体像はまだ埋まっておらず、断定すると外れた family で誤りになるため)。**firmware 自身のクロックのまま見たいときは attach のあとに reset する**: `ch32rv run <elf> --no-flash --source dmdata|dmseq|rtt`(接続 → DMI reset-halt → 流す。firmware は再起動する)か、ボードの reset。attach しないのは `uart` だけ。同じことは `target info` / `read` / `dbg` / `arduino monitor` にも当てはまる(警告は monitor だけが出す)。
- **CH32V103 は attach で program を起動し直す**: WCH-Link の AttachChip は V103 の生きた GPR s1(x9)を上書きし(WCH-LinkE では chip id、WCH-Link(CH549)2.12 では `0x0297df3f`。元の値はどこにも残らない)、hart を止める。Link は DetachChip で(`dbg halt` の後でも)hart を走らせるので、そのままでは program は次に s1 を使ったところで落ちる(mcause = 4)。そのため WCH-Link 越しに V103 に attach するコマンドは、reset していなければ離す前に soft reset で program を起動し直す。target を走らせたまま持つ `monitor`(dmdata / dmseq / rtt / sdi)、`arduino monitor` の rtt / sdi、WCH-Link のブローカーは、attach の直後に起動し直す。V103 での Link の高速読み出しは attach で Link が用意したものの上で動き、program が走った後は 0 を返して次の DMI 書き込みを失敗させる(WCH-Link(CH549)2.12 で実測)ので、V103 の RTT とブローカーのメモリ読み出しは Debug Module で読む。warning `attach-corrupts-register` を出す。gdb は前から attach の後に起動し直している(§gdb)。OEP の probe の attach は AttachChip を使わないので当てはまらない。
- **CH32V205 も同じく起動し直す**: WCH-LinkE(2.22)の AttachChip は、V205 の family(DB では CH32V205 と CH32V203CCT6)の `s0`(x8)と `dscratch0` を `0xE000D004` にしたまま戻さない(接続の前に送るチップの種類の値を変えても同じ。元の値はどこにも残らない)。`s0` にポインタを持って走っているプログラムは、次にそれを使ったところで例外になる(`mtval` `0xE000D008`)。V103 と同じく、WCH-Link 越しに attach するコマンドは離す前に program を起動し直し、`monitor`、`arduino monitor`、WCH-Link のブローカー、gdb は attach の直後に起動し直す。warning `attach-corrupts-register` はどのレジスタかを名指す。ArduinoCore-CH32RV の DMSeq のコンソールの sketch で、0.30.4 は接続の後に READY を返さず、今は monitor でも pluggable monitor でも、ブローカー越しの `read` を挟んでも返ることを確かめた(V205RCT6、LinkE 2.22)。
- **CH32M030 も同じく起動し直す**: WCH-LinkE(2.22)の AttachChip は、M030 の `s0`(x8)と `dscratch0` を `0x1FFFF7F4` にする(attach の前に書いた値も、attach の後には `0x1FFFF7F4` で読める)。V205 と同じ扱いで、warning `attach-corrupts-register` を出す。ArduinoCore-CH32RV の DMDATA のコンソールは、monitor の接続の後に `loop()` でロードの例外(mcause 5、mtval `0x1FFFF7F4`)になり、既定の割り込みハンドラで止まっていた。また、M030 では Link の soft reset が石を reset しない(`flash` の後も hart はローダーの `0x20000004` で止まったままだった)ので、WCH-Link 越しの M030 の reset は Debug Module の `ndmreset` で行う。今は `flash` の後に sketch が走り、dmdata / rtt の monitor で READY が返る。
- **WCH-Link の接続は、答えが無い(0x55)か chip id が 0 なら 1 回だけやり直す**: target が自分の flash を消している間に AttachChip が当たると、LinkE はそのどちらかを返し、hart を止めたまま残すことがある。DetachChip を送っても動かないことが多く、間に DetachChip をはさまない次の AttachChip(30 ms 後)で戻る。CH32V307VCT6(HSI 8 MHz、256 B の fast erase を約 850 回続けるローダー)と LinkE 2.23 の実測(2026-12-23)で、更新中の `reset` 238 回のうち 91 回がこうなり、88 回は 2 回目でつながった。やり直さないと、0x55 の 8 回は 8 回とも止まったままだった。残りの 3 回は何度やり直しても 0x55 で、target の電源を入れ直すまで戻らなかった(flash の中身は壊れない)。target が居ないときの exit 20 は約 0.6 秒遅くなる。`--connect-under-reset` と `--attach-wait` は自分で繰り返すので対象外。
- **CH32H417 は sketch の hart を相手にする**: ArduinoCore-CH32RV の既定のビルド(CPU Core = V5F)では、reset の後に core 0(V3F)が core 1(V5F)を起こし、自分は割り込みを切って wfi で待つ。sketch と DMSeq / SDI / RTT のコンソールは V5F で動く。WCH-LinkE の AttachChip は、コマンドが選ばなかった hart(既定では core 1)を止める。単発のコマンドは離す前に走らせ直す(前から)。target を走らせたまま持つ `monitor`、`arduino monitor`、WCH-Link のブローカー、SDI の転送は、attach の直後に、attach の前に走っていた hart をすべて走らせ直す。さらに monitor・Arduino のモニタ・ブローカーでは、core 1 が走っていたなら、session の相手(止める・メモリを読む・走らせる)を core 1 にする。メモリの読み出しは DATA0 を通り、走っている V5F の DMSeq がそこを書くので、core 0 越しの読み出しは flash ではなくコンソールの語を返したため。H417 のブローカーのメモリ読み出しは Link の高速読み出しを使わず、Debug Module で読む(同じ条件で flash に無い語を返した)。ArduinoCore の selfcheck(V5F のビルド)で、0.30.4 は monitor でも pluggable monitor でも READY を返さず、今はどちらも返る。ブローカー越しの `read` は flash の中身と一致し、`read`、`target info`、`monitor sdi off`、`flash`、`reset` の後も V5F は走り続ける(LinkE 2.22)。V3F だけのビルドでは core 1 は眠ったままなので、これまでどおり core 0 を相手にする。
- **CH32H417 の V3F だけのビルドも起動し直す**: WCH-LinkE の AttachChip は、H417 の core 0(V3F)の `a0`(x10)を、およそ 2 回に 1 回 0 にする(2.22 で 9 回中 5 回、2.23 で 15 回中 7 回。core 1 の GPR は変わらない)。attach の前は DMI がすべて 0 を返すので、元の値を先に読んでおくこともできない。core 0 で走っているプログラムは、`a0` を使っている命令で止められると壊れる。ArduinoCore-CH32RV の V3F のビルドでは、`SerialDMSeq.available()` の入口(`a0` = `this`)で止められると、sketch が無い 1 byte を読み、次の行の頭に `\xff` が入った(`UNKNOWN 2 [\xffready …]`)。そのため **core 0 だけが走っていた**(core 1 は走っていなかった)H417 は、V103 / V205 と同じく、離す前、あるいは `monitor`、`arduino monitor`、WCH-Link のブローカー、SDI の転送、gdb では attach の直後に、program を起動し直す(warning `attach-corrupts-register`。レジスタ名は `a0 (core 0)`)。**両方の core が走っていた**とき(既定の V5F のビルドでは core 0 は wfi で仕事を待つだけで、`a0` は仕事を受け取ってから使う)は起動し直さず、warning `attach-may-corrupt-register` だけを出す。`dbg` のコマンドは hart を見ないので、H417 では起動し直さない(調べたい状態を消さないため。`dbg` の後に走らせた program は `a0` が壊れているかもしれないので、`reset` で起動し直す)。
- **LinkE の SDI 転送は `monitor sdi on|off`(と `flash --sdi on|off`)で明示して切り替える**(2026-11-26、ユーザーの判断。monitor の source は転送の設定を変えない。0.35.0 にあった `sdi-forward` は外した。転送で読むなら `monitor sdi on` の後に `uart` で読む。V307 で、転送の間は `uart` に SDI の行だけが届き、切ると UART に戻った。速さは 48 byte の行で、DMI の `sdi` が約 194 行/秒、転送が約 395 行/秒、OEP の `sdi`(V203)が約 560 行/秒で、どれも欠けなし)。**Link を開く ch32rv のコマンドは、どれも転送を切る**: WCH-LinkE(2.23)は GetProbeInfo(`81 0d 01 01`)を受けると SDI 転送を止め、CDC を UART に戻す。ch32rv は Link を開くたびに最初に GetProbeInfo を送るので、`monitor sdi on`(と `flash --sdi on`)の後に Link を開く ch32rv のコマンド(`probe info`、`target info`、`flash`、attach する monitor、`auto` など)を 1 つ流すと、転送は切れる。USB を開いて閉じるだけ、SetSpeed、AttachChip、DetachChip では切れない(V307、LinkE 38EF8F06BDC2、2026-11-26 に 1 つずつ送って確かめた。ArduinoCore-CH32RV の測定で、`auto` を開くと転送が切れたことの原因)。Link を開かない `monitor --source uart`(CDC だけ)は切らない。なので転送で読むのは、`monitor sdi on` の直後に `uart` で読むときだけで、IDE の `auto` では読めない。以下は転送そのものの性質: CDC を誰も読まないまま SDI の転送を有効にしておくと、LinkE は target の SDI 出力を、UART bridge が host へ送る buffer に溜め続ける。そしてあとで、UART が受けた byte の代わりに、同じ量の古い SDI 出力を送る。UART の試験で、何分も前に書き換えた sketch の `SDI <build> <n>` の行が、開くたびに少しずつ届いた(折り返しは届かない)。WCH-LinkE 2.22 + CH32V203 / V307 で実測し、probe の電源の入れ直しでしか直らなかった。**`monitor sdi off` は転送を止めたあと、line rate を一度別の値にして戻し、LinkE の buffer を空にする**(rate を変えると LinkE は持っている分を捨てる。同じ rate の設定では捨てない)。そのため、ほかのツールや `flash --sdi on` / `monitor sdi on` で有効のまま残った状態も、これ 1 つで直る。CDC を他が開いているときは空にできないので、warning `cdc-not-cleared` を出す。
- **WCH-Link で source を同時に開いたとき**(ArduinoCore-CH32RV の確かめ、ch32rv 0.34.0、2026-11-26。スケッチは uart / 郵便受け / rtt に同じ行を出す):
  - **LinkE の SDI 転送の間は、CDC に UART の出力が届かない**: `monitor sdi on` の間は SDI の出力だけが届き、UART の行は 1 行も届かなかった(UART の橋渡しが止まる)。`sdi off` で戻った。uart と SDI を一緒に読むには、転送は切ったまま DATA0 を DMI で読み、SDI の書き方を ch32rv で解く必要がある。
  - uart(CDC)を開いたまま `dmseq` で attach しても、uart は続いた(LinkE 一体型の V307、既定の 144 MHz。`attach-reclocks-target` は出たが、既定のクロックでは変わらなかった)。V103 は attach の後に ch32rv がスケッチを起動し直し(`attach-corrupts-register`)、uart も `dmseq` もそこから続いた。
  - `dmseq` / `dmdata`(Link のブローカー経由)を開いている間に、別のプロセスで `rtt` を開くと、Link を取れずに待ち続けた(`rtt` はブローカーを通らず Link を自分で開くため)。郵便受けと rtt を一緒に読むには、1 つの monitor が同じ接続から両方を読む形が要る。
- **WCH-Link(CH549)は SRAM を Debug Module で読む**: CH549 の Link(2.12)の高速読み出しで SRAM の上の方を読むと、止めた hart の `s1`(x9)が読み出しの終わりの番地に、`a0`(x10)が `0xE0000000` に書き換わる(CH32V203RBT6 で `0x2000F000` から 4 KiB を読んで実測。flash の読み出し、SRAM の下側の読み出し、WCH-LinkE では、どの GPR も変わらない)。`monitor --source rtt` は control block を探すために SRAM を全部読むので、走っている program の `s1` が壊れた。ArduinoCore-CH32RV の console-rtt は `if (s1) …` の先の自分に飛び続けるループに入り、入力も出力も通らなかった。そのため CH549 の Link では、SRAM にかかる読み出し(RTT と `read`)は Debug Module で読む。flash の読み出しは高速読み出しのまま。その分遅く、64 KiB の走査 1 回に約 9 秒かかり、PC が混んでいるとその何倍にもなる(CH32V203RB で最長 94 秒、2026-12-26)。control block が見つからないとき、走査は 2 回だが、2 回目は最初の走査が始めの 3 秒に読んだ所だけ(スケッチが起動の途中で block を置くのを待つため。後から読んだ所は見直さなくてよい)。
- **rtt の channel**: control block の up[0] / down[0] のみ流す。複数 channel を持つ block は warning `rtt-channels` を出す(channel を選ぶ機能は無い)。

5 つの `--source` は「5 本の並列 port」ではなく、**2 種類の host 機構**に分かれる(ArduinoCore-CH32RV の Serial / SerialSDI / SerialDMDATA / SerialRTT ライブラリが target 側の一次仕様)。

| source | target lib | host が受ける機構 | 対応 probe | 方向 | 備考 |
|---|---|---|---|---|---|
| `uart` | `Serial`(HW UART) | probe の **CDC port を開く**(serialport) | LinkE/LinkW の UART bridge | RX(TX 可) | 物理 TX/RX 配線が要る |
| `sdi` | `SerialSDI` | **host が DMI で DM data0/data1 を polling**(WCH SDI_Printf の framing: 低 byte = 文字数 1〜7、上位 3 byte と data1 に 7 文字まで。読んだら data0 = 0)。OEP の probe では probe の console の sdi | 任意(WCH-Link は CH549 も可)、OEP | RX のみ | CDC を使わないので `uart` と同時に読める。core は halt しない |
| `dmdata` | `SerialDMDATA` | **host が DMI で DM data0/data1 を polling**(minichlink `-T` の framing、7 byte out / 3 byte in) | 任意(CH549 も可) | 双方向 | CDC を使わない。core は halt しない |
| `dmseq` | `SerialDMSeq` | **host が DMI で DM data0/data1 を polling**(通番 + CRC-8 の framing。6 byte out / 2 byte in) | 任意(CH549 も可) | 双方向 | `dmdata` と同じ mailbox の**別 framing**。CDC を使わない。core は halt しない |
| `rtt` | `SerialRTT` | **host が DMI で RAM の RTT ring buffer を read/write**(`_SEGGER_RTT` を symbol/scan で発見) | 任意 | 双方向 | CDC を使わない。core は halt しない |

要点:

- **`sdi`(既定の SDI の経路)は ch32rv が DMI で郵便受けを読む**(0.34.0 までの `sdi` は LinkE の転送だった)。LinkE の SDI 転送を使わないので、`uart`(CDC)と同時に読め、Link の設定に触らない。LinkE の転送が有効のまま(ほかの道具で有効にした直後など)だと LinkE が先に frame を取るので、3 秒 frame が来なければ warning `sdi-quiet`(`ch32rv monitor sdi off` を案内)。郵便受けに別の framing(bit 7 の立った dmdata / dmseq の語)があれば warning `sdi-no-console`。開くときに attach や flash が data0 に残した語(`0xffffffff`、`0xe339e339`)を消す(SDI_Printf は data0 が 0 になるまで待つため)。SDI_Printf は郵便受けが空くまで待つので、USB 越しの DMI で読む分、LinkE の転送(約 30 µs ごと)より出力の多い sketch は遅くなる。CH32M030(LinkE 2.23)で、100 ms ごとの行が 5 秒で 50 行、欠けずに届いた(`monitor` と `arduino monitor` の `wchlink://` とも、2026-11-26)。 ArduinoCore-CH32RV の確かめ(V307、LinkE 38EF8F06BDC2、6da9dd6): SDI / DMDATA / DMSeq の sketch を 3 回ずつ、`dmseq` → `sdi` → `dmdata` の順に開き、9 回とも正しい 1 つだけが読めた(化け 0)。違う方式では `dmseq-no-console` / `sdi-no-console` が出て(`dmdata` は黙る)、その間も sketch は止まらなかった。`uart` と `sdi` を同じ Link で同時に開き、12 秒で両方 24 行ずつ届いた。
- **`auto`(`arduino monitor` の既定、`monitor --source auto`)**: target が使う経路を全部同時に読み、1 本にまとめる(`cli/src/auto_console.rs`)。
  - **RTT は探さない**: CH32 では、probe は hart を止めないとメモリを読めない(system bus access が無く、abstract memory access は走行中だと cmderr 4。WCH-Link の読み出しのコマンドも、走行中は chip id の繰り返しを返す)。探すのも読むのも sketch を止める(自分のループの間隔を測る sketch で 2026-12-01 に実測: 1 回の読み取りで LinkE 約 7〜11 ms、OEP 約 9〜15 ms。窓を一度に読むと V307 で 1.18 秒)。`--source rtt` を明示したときは読む(RAM を 256 B ずつ、1 歩ごとに止めて探す)。ArduinoCore-CH32RV は SerialRTT を外す。
  - 読む組: UART 系(serial の口 / WCH-Link の CDC の `uart`、OEP は口のラベルに rx / tx があるときの `fixture-uart`)、郵便受け系の 1 つ(dmseq / sdi / dmdata の sketch が使うもの)。出力は経路ごとに行でまとめて出す(2 つの経路の行が混ざらないように。途中の行は伸びている間は持ち、最後に伸びてから 150 ms、長くても 1 秒で出す。RTT の走査のような長い 1 周の間は待ちに数えない。途中の行を出した後にほかの経路の行が来たら、先に改行する。DMDATA の行が固定の 100 ms では UART の行に割られた)。開いた直後に 1 行だけ `[ch32rv monitor] auto: uart; looking for dmseq / sdi / dmdata, rtt` の形で知らせる(`auto` が効いていることが分かる。2026-11-26 のユーザーの判断で、見つかった・探すのをやめた・再起動のたびの行は出さない。`auto` は経路を区別しない作りで、出力が窓に出れば読めていると分かるため。問題は warning で知らせる)。
  - **WCH-Link**: CDC を先に開き、LinkE の CDC の buffer を空にする(line rate を一度変えて戻す。誰も読まなかった UART の出力を LinkE が溜めていて、前の sketch の行が最初に出た)。それから attach し、DATA0 に attach / flash の残した語(どの framing の形でもないもの)があれば 0 にする(走っている sketch が置いたフレームは読み手に残す)。reset は、attach が走っている sketch の耐えられないレジスタを上書きする系列(CH32V103 の s1、CH32V205 / M030 の s0、CH32H417 の a0)だけでする。ほかは開いても sketch を再起動しない(以前は毎回 reset し、V307 で millis() が 0 から始まった)。attach が変えたかもしれないクロックは ArduinoCore-CH32RV が自分で 1 ms 以内に戻す(SysTick の割り込みが SystemInit をやり直す)ので、`attach-reclocks-target` は出さない。郵便受けは 1 つの読み手が語の形で見分ける(bit 7 が 0 で 1〜7 なら sdi、bit 7 が 1 で CRC が合えば dmseq、残りの `0x80 \| (n+4)` は dmdata)。見分けた後に `*-no-console` が出れば見分け直す。**target の再起動で見分け直す**: DMSTATUS を 50 ms ごとに読み、`anyhavereset` か、`allresumeack` が落ちたら再起動とする(WCH の DM は sketch 自身の再起動(CH32RV.restart())で `anyhavereset` を立てないが、`allresumeack` は落ちる。走っている hart への resume は ack しないので、hart を一瞬止めて走らせて立て直しておく。こちらの RTT の halt の後も立て直す。V307 で実測)。再起動では、送っていない入力を捨て、RTT も探し直す。開くときの reset の前に CDC の受信を捨てる(切れた行の尾を出さない)。RTT は開いた後(と dmseq の SYN = target の再起動の後)0.5 / 2 / 4 秒に 1 回ずつ探し、見つかれば 50 ms ごとに読む。RTT で hart を止めている間は DATA0 / DATA1 を控えて戻す(DM 越しのメモリの読み書きは DATA0 / DATA1 を通るので、戻さないと SDI と DMDATA の入出力が切れた。V307 で実測)。 郵便受けの形の見分けで、dmseq の CRC にも dmdata の数の欄(低 6 bit が 4〜11)にも合う語は、次の別の語で決める(dmdata の語が偶然 dmseq の CRC に合うのは 256 回に 1 回)。語が 1 秒変わらなければ dmseq とみなす(dmseq の target に dmdata として答えても待つだけだが、dmdata の target に dmseq として答えると見分け直すまで止まる)。
  - **WCH-Link をほかの ch32rv に渡す**: 書き込み・gdb・dbg・別の monitor などが同じ Link を使おうとすると、`auto` は Link を手放し、終わったらつなぎ直して、方式を見分けるところから続ける(§3.7 の「使いたいという印」)。その間も UART(CDC)は読み続ける。debug の console の出力は、手放している間は読めない(書き込みの後は、起動し直したスケッチの最初の行から読めた。V203、CH549)。打った分は捨てず、戻ってから送る。4 秒より長いときだけ `[ch32rv monitor] link-in-use: …` を 1 行出す。開くときに gdb などが使用中なら、同じ行で理由を出して UART を読みながら待ち、空いたら debug の console も読む。空いたのに 10 秒つなぎ直せなければ、UART だけで続ける(warning の行。UART が無ければ理由を出して終わる)。0.68.0 までは Link を閉じるまで離さず、開いている間の書き込みと gdb は `--lock-timeout` の後に exit 13 だった。
  - **OEP の probe**: target を reset しない。console の方式は、probe の riscv-dm で郵便受け(DATA0 / DATA1)を読んで(止めず、答えず)、WCH-Link と同じ規則で決め、その方式で console を開く(以前は 3 秒ずつ順に試し、dmdata の最初の行が 6.9 秒後だった)。次の方式は別 thread で開く(1 周の中で開くと fixture UART の行を止めた)。monitor を閉じるときは、console のストリームを明示的に閉じる(op close)。probe はそこで郵便受けに答えるのをやめるので、target は読み手が居なくなったことをすぐ知る。決まった console が 5 秒黙ったら方式を試し直す(OEP では target の再起動が見えないため。黙っているだけの sketch でも 5 秒ごとに試し直すが、違う方式は黙るだけなので害は無い)。
  - **素の serial の口**(WCH-Link も OEP の住所も無い): `uart` だけ(知らない口に OEP の confirm は送らない)。
  - **送信**: sketch の出力が最後に来た経路へ(uart / dmseq / dmdata。sdi は返せないので UART)。何も来ていなければ UART。UART が無ければ、受け取れる経路が決まるまで取っておく。経路ごとに順を保ち、落とさない(dmseq は 2 byte、dmdata は 3 byte ずつ)。target の再起動(dmseq の SYN)では、送っていない入力を捨てる。WCH-Link の開くときの reset の前に打った分も捨てる。
  - 実測(2026-11-26、ArduinoCore-CH32RV の mixprobe: Serial・郵便受け・RTT に同じ行を 0.5 秒ごと、受けた行を全経路に返す): V307(LinkE 38EF8F06BDC2)の SDI / DMDATA / DMSeq / DMSeq+RTT の 4 つで、決まった経路が正しく、12 秒の行が全経路で欠けず(DMSeq+RTT は 3 経路で 72 行)、入力は最後に出力が来た経路に届いた(SDI のときは UART)。`arduino monitor` の `wchlink://` でも同じ。WeAct X035(OEP、`fixture-uart` のラベルなし)の SDI / DMDATA / DMSeq / DMSeq+RTT で、方式を順に試して決まり(DMDATA は 6 秒後)、入力は決まった経路へ届いた。CH32M030 の SDI で 6 秒 55 行、欠けなし。再起動のたびに郵便受けを替える sketch(mbswap: dmdata → dmseq → sdi → dmdata)で、V307 は再起動の 200 ms 以内に、V203(OEP、`fixture-uart` のラベルあり)は 5〜8 秒で、それぞれ正しい方式に決め直した。V203 で `fixture-uart` + dmseq + rtt の 3 経路も 30 秒で欠けなし(ArduinoCore-CH32RV の確かめ)。
- **`sdi`・`dmdata`・`dmseq` は同じ DM data0/data1 レジスタを使うが framing が違う**。SerialSDI は WCH SDI_Printf の framing(低 byte が文字数 1〜7、bit 7 は 0)、SerialDMDATA は minichlink framing(低 byte が `0x80 | (文字数+4)`)。bit 7 で 2 つは分かれ、ch32rv の `sdi` は bit 7 の立った語に触らない。target sketch は SerialSDI・SerialDMDATA・SerialDMSeq のどれか 1 つのみ(排他)。
- **`dmdata` / `rtt` は CDC を一切使わず host が debug transport(DMI)で読む**。LinkE forward 不要でどの probe でも動き、双方向。これが「UART/SDI 以外の形式」。`dmdata` は SerialSDI 出力も(LinkE forward せず)DMI 直読みできる利点がある。
- **届かなかった出力を伝える**: `monitor` は、読む前に消えた分を `warning[output-lost]: <N> byte(s) …`、target が自分で捨てた所を `warning[output-discarded]: … in <N> place(s) …` として stderr に出す(`--json` では stderr の `warn` event)。返事の無い記録で、target が黙っていたのか、返事が途中で失われたのかを区別するため。まとめて 1 秒に 1 回まで、終わるときに残りを出す。何も失わなければ何も出ない。開いて最初の出力より前に捨てられた分は数えない(まだ誰も読んでいない)。
  - `output-lost` は OEP の probe(と WCH-Link のブローカー)の console と fixture UART。ストリームの位置から数えた正確な数。V103(OEP)で、monitor を 6 秒止めて再開したとき、行の番号から数えた 106168 byte と一致した。`output-discarded` は dmseq(OEP、WCH-Link 直接、ブローカー経由)と HID シリアル。数は分からない。ブローカーは dmseq の D を、console の marks の lost の印(target_discard)として client に渡す。sdi・dmdata・rtt・uart には、欠けを知る手段が無い。
  - 行の途中で欠けたら、どちらもそこに改行を入れる(前後の別の行がつながって見えないように)。
  - `arduino monitor` では、両方を `CH32RV_MONITOR_LOG` に時刻つきで書き、画面には `output-lost` だけを独立した行 `[ch32rv monitor] warning: …` で出す(速く出し続けるスケッチは捨てるのが普通なので、`output-discarded` は画面に出さない)。
  - 一時停止(Ctrl-Z → fg)や、CPU をもらえずに止まっていた monitor は、再開後に続きから読む。
- **`dmseq` は `dmdata` と同じ DM data0/data1 を使う別 framing**(OEP `target.console` framing 2。仕様は oep-spec の `docs/target-console-dmseq.ja.md`)。両方向に 1 bit の通し番号と全 word の CRC-8 があり、**答えの書込みが落ちたときの重複と、それを直そうとしたときの欠落を区別できる**のが `dmdata` との違い。CRC は必須で、実際 attach が DATA0 に残す `0xffffffff` や CH32V30x の flash が残す `0xe339e339` を弾くのにも効く(後者は bit7 が 0 なので、CRC が無いと target が有効な答えとして受け取る)。target sketch は `SerialDMDATA` と `SerialDMSeq` のどちらか一方のみ(排他)。bit 6 は D(target がその前に byte を捨てた)で、行の途中に D の付いたフレームが来たら、ch32rv はそこで改行して前の行を切る(OEP の probe 経由では、probe が捨てた後の最初の byte の前に付ける lost の印 detail target_discard 0x40 を console の marks から読み、同じ位置で切る。marks を持たない probe では切れない。試作で確かめた改訂。target は host の答えを待たず、最後の答えから 100 ms で host の有無を決め、居ない間は捨てる。以前の bit 6 は TO で、warning `dmseq-target-timeout` を出していた)。3 秒フレームが来なければ warning `dmseq-no-console`。
- port は VID/PID/serial/interface から決め、COM 番号・`/dev/tty*` の番号に依存しない。`--probe name:bench-01` から同一物理 device の CDC を引けることが HIL の要件。
- 実装は 2 backend に割れる: **CDC serial backend**(`uart`)と **DMI backend**(`sdi`/`dmdata`/`dmseq`/`rtt`。core を halt せず running 中に DMI read/write。`rtt` は poll ごとに一瞬 halt)。WCH-Link の `sdi`・`dmdata`・`dmseq` はブローカーを通る(console の mechanism 3 = sdi)。

### 4.6 gdb

```text
ch32rv gdb [--listen 127.0.0.1:3333 | --pipe] [--reset-halt] [--no-flash]
ch32rv -s <dir> -f <file>... -c "gdb_port pipe|<N>" ...      (OpenOCD の引数。下の「OpenOCD として」)
```

- 常に probe の**ブローカーの client** として動く(OEP の probe も WCH-Link も。WCH-Link でブローカーが無ければ起動する)。同じ probe の monitor(OEP の Auto / dmseq / rtt、WCH-Link の dmdata / dmseq / sdi)を開いたままデバッグできる。WCH-Link の `auto` の monitor は、gdb の間は debug の console を休み(UART は続く)、gdb が終わると戻る。
- **gdb が走っている間、同じ probe にほかのコマンドは attach できない**(`flash`、`target info`、2 つ目の `gdb` など。exit 13 で gdb の pid を名指してすぐ断る)。ブローカーは 1 本の接続を全 client に貸すので、別のコマンドの halt / resume / 書き込みが session の Debug Module の手順の間に入ると壊れた(1 回目の `arduino-cli debug` の server が残ったまま 2 回目を始め、flash breakpoint の page 書き込みの途中で cmderr 4。2026-11-30)。monitor の console は attach しないので流れ続ける。ほかのコマンドも走る間は同じ hold を持つので、gdb はそれを `--lock-timeout` まで待つ。
- `--probe` が無ければ、つながっている debug probe(RISC-V モードの WCH-Link と USB の OEP の probe を合わせて)が 1 台ならそれを使う。2 台以上なら候補を出して exit 14。
- `--pipe`: TCP でなく stdin/stdout で GDB と話す(`target extended-remote | ch32rv gdb --pipe`)。ログは stderr。GDB が終わって stdin が閉じたら抜ける。
- **GDB が居なくなったら終わる**(exit 0): `detach` / `kill` のほか、接続を閉じただけ(`disconnect`、GDB が落ちた)でも同じ。プログラムの実行中でもすぐ気づく。残った breakpoint(hardware trigger、RAM、flash)をすべて外し、止まっていれば走らせてから抜ける。サーバーごと落とされたとき(Windows では gdb が終わると pipe の子も落ちる)は外せず、hardware trigger は system reset でも flash の書き込みでも消えない。そこで次の `flash`・`reset`(走らせるとき)・gdb の接続が、debug mode に入る trigger を消し、`note: took out …` と伝える(CH32V305 で、番地 0 の trigger がリセットのたびに最初の命令で止めた。2026-12-29)。
- `--reset-halt`: GDB がつながったら target を reset し、リセットベクタで止めてから相手をする(probe-rs の `gdb --reset-halt` と同じ意味)。riscv-dm の reset(halt)。
- `--no-flash`: `load`(vFlash)を断る(GDB はエラーを出す)。
- **無い番地の読み書き**: program buffer の中で例外が起きると(cmderr 3)、H417・V407・X315 は a0・mcause・mtval を書き換える。GDB が求めた番地は、この 3 つを控えてから読み書きし、例外のときに戻す。1 度読めた 1 KiB の block は控えを省く(毎回だと遅い)。書き込みは毎回控える。
- **`load`**: GDB に memory map(code flash を 0x0000_0000 の別名と 0x0800_0000 に。大きさは DB の型番、消去単位は loader の page。ほかは RAM)を渡し、vFlash で受ける。書き込みは `flash` と同じ RAM loader(reset-halt してから書き、照合する)。書き込みの後、core の設定(ebreak、trigger)を入れ直す。
- **`monitor` コマンド**(GDB の front end が OpenOCD に送るもの): `reset halt` / `reset init`(reset してリセットベクタで止める)、`reset` / `reset run`、`halt`、`resume`、`gdb_sync`(次の `stepi` を、step せずに止まったことにする。OpenOCD と同じ)、`shutdown`(`shutdown command invoked` と答えた後にサーバーを終える。OpenOCD と同じ。WSL から起動した Windows の ch32rv のように、IDE がプロセスを止められない場合に IDE が送る。target はそのまま)。ほかは一覧を返す。
- memory map があると GDB は flash の番地に自分で HW breakpoint(Z1)を使うので、trigger の無い core(や slot の尽きた core)は Z1 を flash SW breakpoint(下)で張る。

**OpenOCD として**: 最初の引数が OpenOCD の option(`-f` / `--file` / `-s` / `--search` / `-c` / `--command` / `-d<N>` / `-l` / `--log_output`)か、実行ファイルの名前が `openocd` なら、OpenOCD の GDB server として動く(arduino-cli の `debug`、cortex-debug 経由の Arduino IDE 2 が OpenOCD の代わりに起動する)。ArduinoCore-CH32RV は `debug.server.openocd.path` をこの ch32rv にする。

- `-c "gdb_port pipe"` は `--pipe`、`-c "gdb_port N"` は TCP の N で待ち、stderr に `Info : Listening on port N for gdb connections`(cortex-debug が待つ行)を出す。`-c "bindto HOST"` は待ち受けの番地(既定 127.0.0.1)。既定は 3333。`-c init` の後の `-c "reset halt"`(または `reset init`)は、OpenOCD と同じく GDB が来る前に reset してリセットベクタで止める(`--reset-halt`。cppdbg から起動する VS Code の拡張機能が、`setup()` の前で止めるために付ける。`init` より前の `reset` は数えない)。Arduino IDE 2(cortex-debug)は `init` / `reset halt` を付けず、接続後に `monitor reset halt` を送るので、動きは変わらない。ほかの `-c`(`telnet_port`、`tcl_port`、cortex-debug の `CDLiveWatchSetup` など)は無視する。
- `-f` / `--file` の値 `ch32rv:chip=<chip>`、`ch32rv:probe=<アドレス>`、`ch32rv:speed=<速度>`、`ch32rv:core=<n>` が `--chip` / `--probe` / `--speed` / `--core` になる(知らない名前は読み飛ばす。`core` は 0.71.0 まで無い)。`core=0` はどのチップでも受け、`core=1` は CH32H417 だけ(ほかは exit 24)。値が空か、arduino-cli が展開しなかったプロパティ(`-p` 無しの `{debug.port}`)なら指定なし。ほかのファイル(OpenOCD の script、cortex-debug の `openocd-helpers.tcl`)は読まない。`-s` は無視する。
- 実機確認(2026-11-30): CH32V203C8T6(OEP の probe、pipe)と CH32V203RBT6(WCH-Link、TCP 50000、cortex-debug と同じ引数)で、`monitor reset halt` → `load` → `monitor reset halt` → `monitor gdb_sync` → `stepi` → `break loop` → `continue` ×2 → `monitor halt` / `resume` / `reset` → `detach`。後の `verify` で一致(flash に `ebreak` が残らない)。

- **CH32H417 の core 1(V5F)**: `--core 1`(OpenOCD としては `ch32rv:core=1`)。ArduinoCore-CH32RV の既定のビルドのスケッチはこちらで動く。GDB が相手にするのは選んだ core だけで、もう一方は走ったまま。
  - **reset して止める**(`monitor reset halt`、`monitor reset`、`--reset-halt`、`load` の後): core 1 は reset の後、core 0 が開始番地を PFIC の WAKEIP1(`0xE000E724`)に書いて event を立てるまで眠っている。core 0 に store の trigger を置いてその書き込みの直前まで走らせ、番地を読み、代わりに共有 SRAM の `0x2013FC00` に置いた 4 語(印を書いて回り続ける)で core 1 を起こす。印を core 0 から確かめてから core 1 を止め、pc に本来の番地を入れ、SRAM を戻す。WAKEIP1 は読めないので、番地は store の元の register から取る。core 1 は最初の命令で止まり、core 0 は普段どおり進む。3 秒待っても起こさなければ(V3F のビルド)、その旨のエラーにする。
  - **眠っている core 1 には触らない**: DMSTATUS では走行中に見える(`0x004f0c82`)。止めると pc 0 で止まり、それを走らせると core 0 用のコードを走り出して、電源を切るまでデバッグの端子が応えなくなった。core 0 を reset vector に止めている間は、DM は core 0 だけを hart とみなす。
  - GDB の `load` は最後に pc を ELF の入口(0)にする。core 1 では、0 を core 1 の開始番地と読み替える。
  - 実機確認(2026-12-29、WCH-LinkE と OEP の probe の CH32H417QEU6、V5F と V3F のビルド): `break setup`、`break loop` ×3、`next`、`step`、`tbreak main`、breakpoint 5 個、`load` → `continue`、`monitor reset` → `break`。V5F は Ctrl-C と、終了後に両 core が走りコンソールが続くことも。
- **attach 時に target flash を書き換えない**(WCH OpenOCD の挙動を再現しない)。flash を書くのは GDB の `load` だけ。
- HW breakpoint(RISC-V trigger module)の slot は、**有無が misa や core 世代と一致しない**ので、attach 時に tselect/tdata1 を実際に叩いて**動的に**数える(下表)。attach ログに実 slot 数を出す。memory map を渡す今の server は Z1 を常に受け、slot が無ければ(尽きたら)flash の番地は flash SW breakpoint で張る(minichlink の `hwbreak+` 偽装と違い、張れない番地は断る)。

  | 実測 | core | family | trigger slot |
  |---|---|---|---|
  | CH32V307 | QingKe V4F | 0x06 | **4**(実発火確認) |
  | CH32X035 | QingKe V4C | 0x0d | **4**(実発火確認) |
  | CH32L103 | QingKe V4C | 0x0e | **4**(実発火確認。step + HW bp 発火 @0x300/0x2ea、attach でレジスタ非破壊) |
  | CH32V203 | QingKe V4B | 0x05 | **0** |
  | CH32V003 | QingKe V2A | 0x09 | **0** |
  | CH32V103 | QingKe V3 | 0x01 | **0** |

  | CH32V205 | QingKe V3B | — | **4**(実行だけ) |
  | CH32X315 | QingKe V3F | — | **4**(実行だけ) |
  | CH32V407 | QingKe V3V | — | **4**(実行とデータ) |
  | CH32H417 | QingKe V3F + V5F | — | **4** ずつ(実行とデータ) |

  ※ V203 と X035 は misa 完全一致(`0x40901105`)なのに trigger 有無は逆 → **misa では判別不可、動的検出が必須**。
- **GDB の `watch` / `rwatch` / `awatch`(Z2 / Z3 / Z4)は CH32V407 と CH32H417(両 core)だけ**(2026-12-30 の実測)。trigger を breakpoint と分け合い、合わせて 4 つまで。ほかの chip では GDB が `Could not insert hardware watchpoint` と断り、session は続く(`delete` で消す)。
  - **使えるかは register から分からない**: V205(V3B)と X315(V3F)は mcontrol の load / store の bit が残るのに、RAM・周辺・flash のどこを見張っても一度も止まらない。X315 と marchid が同じ H417 の V3F は止まる。V307・X035・L103 は bit も残らない。なので、実機で止まった family だけ受ける(`data_triggers_fire`)。置けたように見えて止まらない形にはしない。
  - 止まるのは読み書きの命令の**直前**(dcsr.cause = 2、pc はその命令)。GDB が自分で 1 命令進めて値を比べる。どの trigger で止まったかの印は無いので、2 つ以上あるときは pc の命令(圧縮命令と WCH の XW も)から番地を計算して決める。
  - 範囲(NAPOT)で見張れるのは V407 と H417 の core 0。`watch` は変数を含む 4 バイト単位で見張り、変数の一部だけの書き込みや、手前から始まる書き込みも拾う(値が同じなら GDB が黙って続けるので、すぐ隣の変数が頻繁に書かれると遅くなる)。`rwatch` / `awatch` は変数の範囲だけ。H417 の core 1(V5F)は番地 1 つしか見張れず、変数(8 バイトなら 4 バイトごと)の先頭から始まる読み書きだけで止まる。
  - DMA の書き込みでは止まらない(trigger が見るのは core の読み書き)。
- GDB が SW(Z0)で要求した `break` は、**動く中で最も安い手段の順**で張る(CH32H417 は例外で (2) が先。起動時にコードを RAM へ写すので、reset で止めた間に書いた `ebreak` は消える): **(1) RAM の `ebreak` memory patch → (2) 空き HW trigger〔摩耗なし〕→ (3) flash page 書き換えの flash SW breakpoint〔trigger 無し core 用、flash 摩耗あり〕**。attach 時に dcsr の ebreakm/ebreaks/ebreaku を立て `ebreak` を Debug Mode 突入(halt)にする(無いと暴走)。patch 後に read-back で着弾を確認。
  - **HW trigger フォールバック**: RAM patch が着弾しない flash 番地で、空き trigger があれば透過的に使う → V307/X035 は通常 `break` が flash で発火(摩耗なし)。
  - **flash SW breakpoint フォールバック**: trigger の無い core でも、検証済み FLASH-controller profile(256byte family)なら **直接 FLASH controller 経路(§4.1 の `erase --range`)で page を read-modify-write** して `ebreak` を焼く。code は低位 alias(0x0000_0000)で走るが FLASH controller には物理 flash 番地(0x0800_0000+off)を渡す。同一 page 内の複数 breakpoint に対応し、page 内容が変わらない set/clear は書き込みを省く。**page を書くのは走らせる直前だけ**(2026-12-29): GDB は止まるたびに全部外して走る前に全部戻すので、その都度書くと V006 の短い session で同じ page を 32 回書き直した。いまは差し引きで変わった page だけを書く(256 バイトまでの page では、その page の最初の 1 つだけはすぐ書き、書き込めるかを確かめる。4 KiB の page〔V407・X315〕は WCH-LinkE だと gdb の応答待ち 2 秒を超えうるので、すべて走らせる直前に書き、書けない page は警告して breakpoint 無しで走らせる)。breakpoint の上からの step は、隠れている命令が register に書くだけなら program buffer から実行し、page を書かない。GDB がメモリを読むと、`ebreak` でなく元のコードを返す。detach 時に全 page を元に戻す。サーバーが強制終了されたときのために、書き換えた page と元の中身を runtime directory の `<probe>.flashbp` に控え、次の `gdb` が、中身が控えのとおりの page だけを元に戻す(`note: took breakpoints out of …`)。**`reset` だけでは消えない**(次の `gdb` か `flash` で消える)。**同じ page を 2 通りの番地(`0xc0` と `0x080000c0`)で指しても 1 つの page として扱う**(別々に扱っていて、片方の `ebreak` を元のコードとして取り込み、外した後も flash に残った)。もう一方の番地で置いた breakpoint に当たると、GDB には breakpoint でなく SIGTRAP の停止として伝える(その pc に breakpoint があると思っていない GDB は、遅れて届いた停止とみなして走らせ直す)。hardware trigger は、与えた番地で走ったときだけ止まる。**CH32H417 では flash に breakpoint を書かない**(8 KiB の page の書き直しが gdb の応答待ちを超えて session が切れ、page 0 が壊れて起動しなくなった。コードは RAM で走るので RAM の breakpoint と 4 本の trigger を使う)。flash の摩耗は残るので attach ログで伝える。program 方式は family 別(PgStart=V20x/V30x、Buffered=V003/V00x/X035/L103。§4.1 の `erase --range`)。**対応: V20x/V30x・V003/CH641・V00x・X035/CH643・L103・V103**。**V103 は attach quirk の対処が前提**: WCH-Link の AttachChip が生きた GPR s1/x9 を chip id で上書きし(元値は保存されない)、resume 後に program が s1 を使う瞬間 fault する(mcause=4 load-misaligned)。→ attach 後に soft-reset して program にレジスタを再構築させてから halt する(profile の `attach_corrupts_regs`。target は再起動する)。実機検証: V103 で flash 上コードへの通常 `break` が複数 `continue` で発火。
- RV32E core(CH32V003、misa.E=bit4)対応: GPR は x0-x15 のみ存在し、x16-x31 を abstract command で読むと cmderr が出て session が落ちる。gdb server と `dbg regs` は misa.E を見て x0-x15 だけを扱う。**GDB にも 16 本 + pc で見せる**: RV32E の ELF を読んだ GDB は 68 byte を待ち、`g` に 33 本(132 byte)を返すと `Remote 'g' packet reply is too long` で止まる。RV32E の hart では x0-x15 と pc だけを返し、target description(`org.gnu.gdb.riscv.cpu`、pc は番号 32)も 16 本 + pc を出すので、ELF が無くても同じ形になる。実機確認: V006(LinkE、ブローカー経由、dmseq の monitor を開いたまま)で ELF ありの break / step / x / detach、ELF 無しで `info registers`。
- gdbstub ベースの GDB server が **register/memory R/W・halt/continue/step・Ctrl-C・SW(RAM+flash)/HW breakpoint** を実機で end-to-end 動作(riscv-none-embed-gdb)。検証: V003/V203 で RAM SW breakpoint が `continue` を停止、V307/X035/**L103** で flash 上の通常 `break` が HW trigger で発火(L103 は step も毎命令前進・attach でレジスタ非破壊を確認)、**V203(trigger 無し)で flash 上の通常 `break` が flash-patch で発火(複数 `continue`・detach で flash が pristine 復元)**。RV32 arch は x0-x31+pc の整数のみ(V4F の FPU の register は見せない)。

### 4.7 isp(factory ISP 経路)

```text
ch32rv isp [--transport usb|uart] [--device <住所>] [--port <serial port>] [--baud <bps>] [--wait <SECS>]
           [--entry none|auto|probe|dfu-detach|touch1200]
           --device: ch32rv-isp://<bus>-<ports> | topology:<bus>-<ports> | <serial port> | ch32rv-app://<id> | VID:PID[:SN]
                     | ch32rv-bootloader://WAIT_FOR_BOOT
ch32rv isp list                                     ISP mode device の列挙。Identify に答えない device(LinkE IAP 等)は区別して表示
ch32rv isp info                                     chip/BTVER/UID/保護状態/config 12 B
ch32rv isp enter [--via probe]                      --probe の debug 線で boot mode を立てて reset(CH32X03x、CH32H417)
ch32rv isp flash <FILE> [--erase chip|sector|keep-store|none] [--verify on|none] [--reset run|none] [--unprotect]
ch32rv isp verify <FILE>                            bootloader が照合(不一致 exit 30)
ch32rv isp erase                                    code flash 全消去(確認あり、--yes で省略)
ch32rv isp reset                                    bootloader を抜けて app を起動
ch32rv isp config get                               option bytes を解いて表示
ch32rv isp config set <key>=<v>...                  option bytes を変更して読み直しで照合
```

- **USB transport**: CH32X035F8U6(BTVER 2.60、`1a86:55e0`)で info / flash / verify / erase / reset を実機確認し、書いた内容は RVSWD の読み出しで照合した。byte の記録は wch-protocols `protocols/pc-to-device-isp.ja.md#x035-bytes`、replay fixture は `tests/fixtures/replay/isp-*-x035.ndjson`。
- **UART transport(実機未確認)**: `--transport uart --port <serial port>`(`--baud` 既定 115200、8N1)。frame は USB と同じで、request を `57 ab` + frame + byte 和、reply を `55 aa` + frame + byte 和で包む(先行実装からの転記)。reply の前の余計な byte は読み飛ばし、和が合わなければ transfer-failed。UART には「現れる」が無いので、`--wait`(entry をしたなら最低 5 s)の間 Identify を繰り返し、答えなければ exit 10。`--entry` は USB と同じ入り方をしてから port を開く。出力の位置は `uart:<port>`(JSON は `at`、`usb` / `topology` は null)。auto-baud と `0xC5` SetBaud は使わない(`--baud` は port の速さだけ)。疑似 bootloader(pty)で info を通した。
- ISP device は USB serial を持たないため、既定は「1 台のみ」の fail-closed(2 台以上は exit 14 で位置の候補を出す)。複数台は `--device` で選ぶ。
- `--device <住所>`: 書く device を 1 つの option で名指す。`--probe` は `--entry probe` の debug probe だけ。
  - `ch32rv-isp://<bus>-<ports>`(discovery の bootloader の住所): その位置の ISP device。アプリには頼まない。
  - `topology:<bus>-<ports>`: その位置の ISP device。居なくて `--entry` があれば、その位置の device をアプリとして頼む(bootloader はアプリと同じ位置に現れる)。`auto` でその位置に何も無ければ頼まない。
  - アプリ: serial port の path(IDE が渡す serial port。裏の USB device を引く。Linux では上流の hub も同じ tty を持つので、他の一致の下に居ないものを本体とする)、`ch32rv-app://<id>`、`VID:PID[:SERIAL]`。先にその device を引き、**その USB の位置の ISP device だけ** を使う。居なければ `--entry` で頼む。アプリが居ない、または複数に当たるとき(チップがもう bootloader に居ると、IDE が選んだままのアプリの port はこう見える)は、`--device` 無しと同じに唯一の ISP device を使う(2 台以上は exit 14 で `ch32rv-isp://` を選ぶよう hint)。ISP device も居なければ、`--entry` がアプリを引けずに exit 10(hint に、今の板の port を選び直すよう出す)。形の誤りと USB の列挙の失敗は止める(exit 2 / 11)。
  - 別の経路の bootloader(`ch32rv-hid://`)は exit 2。
- `--wait <SECS>`(既定 0): device が無ければその秒数だけ待つ。最初に、入り方(Boot キーを押したまま USB を接続、または `--entry probe`)を stderr に 1 回出す。期限切れは exit 10。
- `--entry probe`: ISP device が無ければ、`--probe` の debug 線で hart を reset vector で止め、`FLASH_KEYR` と `FLASH_BOOT_MODEKEYR` を外し、`FLASH_STATR.BOOT_MODE` を立てて reset してから、最大 5 s 待つ。flash の中身を先に走らせないので、壊れた image が入っていても入れる。OEP の probe と WCH-Link の両方で使える(WCH-Link は DMI の reset-halt で捕まえ、最後は probe の system reset)。family は CH32X033 / X035 / H417 だけ(他は exit 24。H417 は RM 46.4 の同じ register と鍵による。H417 の ROM が USBFS(PA11 / PA12)で download を受けるのは、USER の USBFSDLEN が立っているときだけ)。WCH-LinkE(fw 2.22)+ CH32X035C8T6 でも、reset 後に `FLASH_STATR` = `0xF000`・PC が BOOT 領域になることを確認した(この板の USB は PC に未接続)。入れたのに ISP device が現れないときは、チップの USB の接続を疑うよう hint を出す。読み出し保護中のチップ(`FLASH_OBR.RDPRT`)には入れず exit 21(bootloader が走らないため。`recover --method unprotect` を hint に出す)。`isp enter` は `--entry probe` で開いて Identify / ReadConfig までして終わる。
- `--entry` は ISP device が居ないときの入り方(既定 `none`)。どれも、入れた後は最大 5 s(`--wait` が長ければそれ)待つ。
  - **DFU について**: ここで使う DFU は、DFU 1.1 の **run-time interface と DFU_DETACH 要求だけ**(アプリに「bootloader へ再起動して」と頼む標準の合図)。その後に現れるのは WCH の factory ISP(`1a86:55e0`、独自 protocol)で、DFU mode の device ではない。**DFU の download(DNLOAD)は使わず、dfu-util では書けない**。DFU mode で書く DFU の device は別の経路(`boot dfu`)。
  - `dfu-detach`: アプリの DFU 1.1 run-time interface(class `0xfe`/`0x01`/`0x01`)へ DFU_DETACH(`21 00`、`wValue` 1000、`wIndex` = interface)。`--device` が無ければ、run-time interface を持つ device がちょうど 1 台のときだけそれを使う(0 台 exit 10、2 台以上 exit 14)。アプリは status stage の前に切れることがあり(Linux では stall)、それでも detach するので、エラーは `warning[dfu-detach]` にとどめて待つ。
  - `touch1200`: アプリの serial port を 1200 bps で開き、DTR を落として閉じる(Arduino の約束)。**`--device` で名指しした device にだけ送る**(無関係な板を reset しないため。無ければ exit 2)。
  - `auto`: 名指しされたアプリが DFU run-time interface を持てば `dfu-detach`、無くて serial port があれば `touch1200`。アプリの serial port が開かず 1200 bps のタッチもできない(アプリが USB を止めた。Windows で「システムに接続されたデバイスが機能していません」)ときは、そう言って(stderr)、BOOT で入れるよう案内し、同じ USB の位置に bootloader が現れるのを少なくとも 60 秒待つ(待つポートと同じ)。DFU run-time interface が開けない(何も送れない)ときも、serial port があれば `touch1200` で入れる(Windows では、アプリが WinUSB を名乗らない DFU run-time interface にはドライバが付かず、「Could not find DeviceInterfaceGUIDs in registry」で開けなかった)。 Windows で確かめた(0.35.7、WeAct の CH32X035F8U6、ISP の bootloader に WCHISPTool の `CH375_A64` ドライバ): `--device ch32rv-app://<id>` で、DFU_DETACH が開けず COM6 の 1200 bps のタッチに切り替わり、bootloader に WCH のドライバのまま書いて照合し、アプリが起動した。BOOT で入れた bootloader への書き込みも通った。アプリの指定が無く `--probe` があれば `probe`。どれも無ければ何もせず、`--wait` の間、入り方を出して待つ。Arduino の upload recipe はこれを使う(`--entry auto --device "{upload.port.address}"`)。
  - **ソフトウェア USB のアプリ**: `isp flash`(`--entry auto` / `dfu-detach`)が入れるアプリが low speed で名前 `CH32RV` の DFU run-time を持つ(ArduinoCore-CH32RV の CH32RVSoftUsbDevice。`--device` のもの、無ければ ISP device の居ないときの唯一の CH32RV アプリ)なら、DFU_DETACH で出るのは工場 ISP ではなく rv003usb 系の HID bootloader なので、`boot hid flash --device topology:<位置>` として書く(stderr にそう 1 行出す。JSON の command は `boot.hid.flash`)。0.52.0 までは来ない ISP を時間切れまで待って exit 10 だった。ほかの `isp` の操作で DETACH の後に同じ位置へ HID bootloader が出たら、待たずに exit 24 で `boot hid flash --device ch32rv-hid://<位置>` を hint に出す。
  - アプリ経由で入れたときは **アプリと同じ USB の位置に現れた ISP device だけ** を使う(X035 で一致を確認)。
  - 実機確認(CH32X035F8U6、ArduinoCore-CH32RV の CH32RVUsbDevice で CDC + DFU run-time interface + HID のスケッチ): `dfu-detach`(アプリの指定無し / VID:PID / serial port / USB の位置)、`touch1200`、`auto`、アプリ指定無しの `auto` + `--probe` のどれも、書込・照合・アプリ再起動まで通った。DFU_DETACH はほぼ毎回 stall で返った。
- **discovery(ArduinoCore-CH32RV と合意)**: アプリの VID:PID はスケッチ次第(既定は pid.codes のテスト用 PID)で serial も自由なので、外から CH32RV のアプリだと分かる印は **DFU run-time interface の iInterface `CH32RV`**(ArduinoCore-CH32RV の `CH32RV_USB_DFU_RUNTIME_NAME` の既定)だけ。名前を変えたスケッチは discovery に出ない(`--device` で名指せば DFU_DETACH は動く)。
  - `ch32rv-app://<id>`: 名前 `CH32RV` の DFU run-time を持つ device。id は USB serial(ArduinoCore-CH32RV の既定はチップの UID 由来なので、別の USB port に挿し直しても同じ名前になる)。serial が無いか、つながっている他のアプリと重なるとき(スケッチは serial を自由に決められる)だけ `usb-<bus>-<ports>`。`wchlink://` と同じ規則。CDC があっても出す(serial port だけでは CH32RV と分からないので、書込はこちらを選ぶ)。low speed のもの(ソフトウェア USB。DFU_DETACH で出るのは工場 ISP ではなく HID bootloader)は出さず、`ch32rv-hid://` の port に出す。label は `<product 文字列> (CH32RV, USB)`、properties は `vid` / `pid` / `serialNumber` / `topology`、hardwareId は serial(無ければ位置)。monitor はその device の CDC port を開く(CDC の無いアプリは「monitor する CDC が無い」で断る)。
  - `ch32rv-isp://<bus>-<ports>`: `1a86:55e0`(Boot キーなどで入った bootloader。約 10 s で app へ戻るので一時的)。`4348:55e0` は WCH-Link の IAP と同じなので出さない。monitor は無い(断る)。
  - `--device` は `ch32rv-app://<id>`(その id のアプリを今の位置で探す。serial が 2 台で重なれば exit 14)と `ch32rv-isp://…`(頼まずにその位置の ISP へ書く)を受ける。upload recipe は `--entry auto --device "{upload.port.address}"` で、tty / ch32rv-app / ch32rv-isp のどれを選んでも動く。
  - `--entry dfu-detach` で `--device` が無いときも、名前 `CH32RV` の DFU run-time を持つ device だけを候補にする(他社の本物の DFU 機器を再起動させないため)。
  - 実機確認(CH32X035F8U6、CDC の無い DFU run-time のみのスケッチ): discovery の LIST に `ch32rv-app://3-2.4.3` が出て、その port から書込・照合・起動まで通った。ISP に入れた後は `ch32rv-isp://3-2.4.3` が出て、その port からも書けた。CDC のあるアプリでは、`ch32rv-app://<serial>` の monitor がその CDC の出力を流すことも確認した。
- `isp flash` は ELF / HEX / bin を code flash 先頭からの 1 塊にし(隙間は `0xff`)、`--erase` は `flash` と同じ値(§4.1 の表)。既定の keep-store と sector は image の長さ分の 1 KiB sector(最小 8)を消し、chip は全 sector を消す。書いた後の `IspEnd` は応答を読んでから終える(読まないと bootloader に残る。wch-protocols `protocols/pc-to-device-isp.ja.md#x035-entry`)。`--reset none` は `IspEnd` を送らずに終える: run = 0 の `IspEnd` では bootloader に残らず、CH32X035(BTVER 2.60)は約 10 秒、次の session を stall で断ってから自分でアプリを起動した([oep] の観測。ch32rv の `isp flash --reset none` の直後の `isp verify` も stall で失敗した)。送らなければ bootloader に留まり(約 60 s)、続く `isp verify` などが通る。アプリへは `isp reset` で戻す。
- `isp config set` / `get` の語彙と `get` の形は `target option set` / `get` と同じ(§4.3)。bootloader の series から family を引く(CH32V10x / F10x → V103、V30x → V307、V20x / F20x → V20x、X03x → X035、L10x → L103)。CH32V00x は部品で DB の field が違うので `user.<field>` は使えず(`db_family` は null)、意味名は V003 / V006 共通のもの。補数 byte は計算し直し、知らない USER の bit は読んだ値のまま。書いた後に ReadConfig で読み直し、違えば exit 30。`read-protect` を変えるときは確認する(`--non-interactive` では `--yes` が要る。off にするとチップが code flash を全消去する)。CH32X035F8U6 で全キーを書いて戻し、option bytes(`0x1FFFF800`)を RVSWD で照合した。`read-protect=on` は `00 ff` を書き、reset 後は RVSWD の flash 読み出しが fault になる。**保護中は factory bootloader が走らない**(X035 BTVER 2.60 の実測。debug 線から入れても、debugger 無しの電源投入後にアプリから DFU_DETACH で入れても、PC 0 で止まり ISP device は現れない)。したがって ISP の `read-protect=off` は使えず、解除は debug 線の `recover --method unprotect`(code flash 全消去)だけ。`read-protect=on` の確認文にもそう書く。BOOT キー(電源投入時の PC17)で入った場合は未確認。
- bootloader は最後の通信から約 60 s で app へ抜ける。一度も話しかけられなければ約 9.3〜9.7 s で抜ける(ArduinoCore-CH32RV の観測)ので、ch32rv は現れ次第 Identify を送る。
- protocol は自前実装(wchisp は GPL-2.0 のため取り込まない)。byte の事実は wch-protocols `protocols/pc-to-device-isp.ja.md#commands`。

### 4.8 boot(custom bootloader 経路)

```text
ch32rv boot dfu flash <FILE> [--format auto|elf|hex|bin|uf2] [--at <addr>] [--device <住所>] [--erase sector|keep-store] [--unprotect]   DFU 1.1 の download(--erase chip / none は exit 24)
ch32rv boot dfu info [--device <住所>]
ch32rv boot hid flash <FILE> [--usb-id <VID:PID>] [--wait <SECS>] [--device <住所>] [--erase sector|keep-store] [--unprotect]  rv003usb / b003fun 系(UIAPduino 等。--erase chip / none は exit 24)
ch32rv boot iap flash <FILE> [--format auto|elf|hex|bin|uf2] [--slot 0|1|2] [--device <住所>] [--wait <SECS>] [--erase sector|keep-store] [--unprotect] [--no-activate]   WeAct の CH32H417 ロジアナ V2 の IAP(1a86:fe17。--erase chip / none は exit 24)
ch32rv boot iap select --slot 0|1|2 [--device <住所>] [--wait <SECS>]
ch32rv boot iap reboot [--device <住所>] [--wait <SECS>]
ch32rv boot uf2 flash <FILE> [--format auto|elf|hex|bin|uf2] [--at <addr>] [--family <ID>] [--board-id <ID>] [--device <住所>] [--wait <SECS>] [--erase sector|keep-store] [--unprotect] [--entry-hint <TEXT>]   UF2 の bootloader(USB ドライブになるもの。TinyUF2。--erase chip / none は exit 24)
ch32rv boot uf2 convert <FILE> -o <OUT.uf2> [--family <ID>] [--format auto|elf|hex|bin|uf2] [--at <addr>]   UF2 のファイルを作るだけ(device 不要)
```

書く device は `--device` で名指す。boot は debug probe を通らないので、`--probe` を付けると exit 2 で断り、hint に `--device <その値>` を出す(環境変数 `CH32RV_PROBE` は他のコマンドの probe なので、boot では見ない)。

- **`boot dfu` の DFU_DETACH**: アプリが走っていれば DFU_DETACH で DFU mode に入れる。列挙直後は、udev の権限付けの前なら 3 秒、ほかが interface を使用中(Linux の EBUSY。何も送られない)なら 8 秒まで待ち、それでも駄目なら「not sent」と理由を出して exit 11。使用中の待ちは `isp`・`boot hid`・`boot iap` の DFU_DETACH にも効く。H417 の SuperSpeed の口で、列挙直後の 24 回のうち 7 回が使用中だった。送ったら `sent DFU_DETACH to … (answer: …)` に相手の答えを添える(status stage の前に切れる device があるので、`endpoint stalled` などでも失敗とは限らない)。2 秒たってもアプリが同じ位置にそのまま居れば送り直し(全部で 3 回まで)、最後に送ってから 10 秒で DFU mode の device が出なければ exit 10。`boot iap` の DFU_DETACH も同じに待って答えを出す(送り直しはしない)。
- `boot dfu` の `--device`: serial port の path、`ch32rv-app://<id>`、`topology:<bus>-<ports>`、`VID:PID[:SERIAL]`(`isp --device` のアプリの書き方と同じ)。無ければ DFU の interface を持つ唯一の device(0 台 exit 10、2 台以上 exit 14)。bootloader の住所(`ch32rv-isp://`、`ch32rv-hid://`)は exit 2。
- `boot hid flash` の書き込みの単位: bootloader の上で chip id(V003 は `0x1FFFF7C4`、ほかは `0x1FFFF704`)を読み、device DB で型番・消去のページ(fast page erase: V003 は 64 B、CH32V00x は 256 B)・code flash の大きさを決める(引けなければ今までどおり V003 として 64 B・16 KiB)。ページごとに石の上で取った CRC-32(stub `crc32.S`、zlib と同じ。1 回のやりとりで 6 ページまで)を image のものと比べ、違えば EVT の FLASH_ROM_WRITE と同じ形で書く: 1 回だけ消し、page buffer を空にし、報告ごとに 64 B ずつ積み(stub `crates/boot/stubs/load64.S`。word ごとの BUF_LOAD をその番地を読んで待つ。BSY を読む待ちは V003 で終わらなかった)、ページに STRT を 1 回(`start.S`)、もう一度 CRC-32 で照合する(0.53.0 までは前後ともページ全体を 64 B ずつ読み戻していた。256 B のページで 4 往復ずつ)。消去・STRT の後 10 ms は USB で話しかけず(bootloader は flash から走り、controller が忙しい間は USB に答えられない。V006 でも V003 でも、その間の転送で書き直すページが出た)、64 B の塊は USB の bit stuffing が最も少なくなる 1 byte の鍵で XOR して送り、stub が戻す(rv003usb のソフトの USB は、0xFF や 0x7F が並ぶような 1 の長く続く報告を毎回拒む)。全部 0xFF の 64 B は送らない。照合で違うページは 2 回まで書き直す。報告は終わりの印(`0x1234abcd`)までしか送らない(rv003usb の bootloader は 8 B のパケットごとに後ろ 4 B の印を見て命令を走らせる。word の読み書きは 128 B が 64〜72 B に)。開いたとき、切った HALT_WAIT を 3 回まで送り、走ったか(答えの先頭が -1)で受けるかを決め(Windows の hidapi は feature report を 128 B に詰めて送るので、SET が通っても走らないことがある)、受けない bootloader(UIAPduino の `1209:b803` は毎回 EPROTO で断り、印も 128 B の最後の 4 B でしか見ない)には今までどおり 128 B 全体を送る。stub は a0〜a5・s0・s1・t1 しか使わず、ra は入口で控えて t1 で戻る(rv003usb の USB 割り込み 7f78d7b は、V00x で 1 ms ごとの SE0 keepalive が t0 を壊して戻り、preamble で諦めたときは t2・ra を前の割り込みの控えで書き戻す。t0 に多項式を置いた CRC は V006 で毎回違う値になった)。CH32V006(rv003usb の bootloader、bench の hub の下)で 35 ページ書き換える 8.9 KB の書き込みが 9.0〜10.1 秒から 4.6〜6.6 秒、同じ像の書き込みが約 2.7 秒から 1.5 秒(10 回と 3 回、どれも verified)。V003(UIAPduino)は 64 B のページなので速さはほぼ変わらない(135 ページで 13〜15 秒)。0.51.0 までは 64 B ごとに消してから書いていたので、256 B のページの V00x では次の 64 B を書くたびに前の分が消え、それでも 64 B ごとの照合は書いた直後に通るので「verified」と出ていた(CH32V006 の rv003usb の bootloader で、11 KB の像の 3/4 が 0xFF のまま。[core] の報告)。Linux で位置の指定があるときは、bootloader を HID の列挙ではなく sysfs の位置(USB device とその下の hidraw)で探し、既知の ID はそのノードで開く(DFU_DETACH の後に待つ間は 50 ms ごとに見る。列挙は 1 回数百 ms かかり、hidraw ができてから見つけるまで 0.7 秒かかっていた)。結果の行は `N page(s) of <page> B changed`、`--json` は `part`・`sector_size`(= ページ)。
- `boot hid flash` の `--device`: 位置だけ。`ch32rv-hid://<bus>-<ports>`(discovery の住所)か `topology:<bus>-<ports>`。無ければ最初に見つかった 1 台。`ch32rv-bootloader://WAIT_FOR_BOOT`(待つポート)は、位置を決めずに、少なくとも 60 s 待つ(入り方と、10 s ごとに残り時間を stderr に出す)。
- **`boot iap`(WeAct の CH32H417 ロジアナ V2 の IAP、`1a86:fe17`)**: IAP は 0x08000000〜0x08005FFF、アプリのスロットは 304 KiB が 3 つ(0: 0x08006000、1: 0x08052000、2: 0x0809E000)、IAP の設定は 0x080EA000〜。64 B の report(report ID 無し)を割り込み EP 0x02 / 0x82 でやりとりする(Linux では usbhid が付かず hidraw が出ないので endpoint を直接。Windows / macOS は hidapi を先に試す)。`flash` は 0x81 でスロットを消し、0x80 で 62 B ずつ書き、長さ 0 で終え、0x82 で 56 B ずつ照合し(番地の欄は無視され、読み位置は消した番地から進むので、同じ流れの中でだけ照合できる)、0x83 で書いたスロットを起動スロットにして走らせる。像は WeAct の更新ツールと同じく 8 KiB まで 0xFF で埋める。ELF / HEX は先頭番地がスロットの基底でなければ断り(0x08000000 向けの像は IAP を置き換えるので debug probe で書く)、`--slot` があれば一致を求め、スロットの終わりを越える像も断る(exit 2)。bin は `--slot` が要る。`--no-activate` は 0x83 を送らず IAP に残す(起動スロットは変えない)。`select` は 0x86(空のスロットは断られる)、`reboot` は 0x85。入り方: `--device` のものが IAP ならそのまま。WeAct のロジアナ(`1a86:5537`)は interface 0 の bulk EP1 OUT に `0xAE`、USB-UART + DAP(`1a86:5540`)は CDC を 2048 baud で開き、ArduinoCore-CH32RV のスケッチは serial port への 1200 bps のタッチ(無ければ DFU_DETACH)。そのあと IAP を同じ位置で待ち、1 秒後からは唯一の IAP を取る(USBSS のアプリは USB 3 のバス、IAP は USB 2 のバスに出る)。`--device` は `ch32rv-iap://<位置>`(discovery の住所。fe17・5537・5540 を出す)、`topology:`、serial port / `ch32rv-app://`、`VID:PID[:SERIAL]`、待つポート。無ければ唯一の IAP、それも無ければ唯一の WeAct のアプリ、どちらも無ければ `--wait` 秒 IAP を待つ(KEY を押しながら電源を入れる)。`flash --probe ch32rv-iap://…` は `boot iap flash --device <住所>` として書く。JSON の `programmer` は `weact-iap`、`scope` は `slot`。プロトコルは WeAct の更新ツール(github.com/WeActStudio/CH32H417_LogicAnalyzer_Upgrade)と実機から。
- **`boot uf2`(USB ドライブになる UF2 の bootloader。TinyUF2。XIAO CH32X035 は出荷時からこれ)**: 像を 256 B ずつの UF2 の block にし(番地は 256 B に揃え、隙間は 0xFF、番地は code flash の先頭から数える。0x0800_4000 は 0x4000)、ドライブに `CH32RV.UF2` として写す。フラッシュに書くのも、全部受けた後に再起動してスケッチを走らせるのも bootloader がする。bootloader 自身は書き換えない。
  - **書く前の照合**: ドライブの `CURRENT.UF2`(あれば先頭の 1 block だけ読む)から、受ける family とスケッチの先頭番地を知る。family が違えば exit 23、像の先頭がそこでなければ exit 24(bin は `--at` の値を添えて exit 2)。`INFO_UF2.TXT` の `Flash Size` があれば、像がそれを越えるときも exit 24。bootloader は合わない block を何も言わずに捨てるので、ここで断る。`CURRENT.UF2` が無ければ先頭番地は確かめられない。
  - **family**: `--family`、UF2 のファイルならそれが名乗るもの、ドライブの `CURRENT.UF2` の順。どれも無ければ exit 2。CH32X035 は `0x699b62ec`。
  - **ドライブの探し方**: 根に `INFO_UF2.TXT` のある USB の mass storage。Linux は sysfs で USB の位置まで分かり、1 GiB より大きいドライブは見ない。2.5 秒たってもマウントされなければ `udisksctl mount` に 1 回頼み、だめなら exit 11(手でのマウントの仕方を出す)。Windows と macOS はマウント済みのドライブの Model と USB の製品名を合わせて位置を決め、同じ板が 2 枚あって決まらなければ exit 14。
  - `--device`: `ch32rv-uf2://<bus>-<ports>`(ドライブの USB の位置。`arduino discovery` には出さない。ほかの板の UF2 のドライブまで IDE に並ぶため)、スケッチの serial port / `ch32rv-app://<id>`、`topology:`、`VID:PID[:SERIAL]`、待つポート。スケッチなら DFU_DETACH(無ければ 1200 bps のタッチ)で bootloader を頼み、同じ位置でドライブを待つ。代わりに工場の ISP が出たら、すぐにそう言って exit 10(UF2 の bootloader 向けに作っていないスケッチ)。無ければ唯一の UF2 のドライブ(2 つ以上は exit 14)。
  - `--board-id`: `INFO_UF2.TXT` の `Board-ID` がこれのドライブだけに書く(位置を名指していて別の板なら exit 23)。`--entry-hint`: ドライブを待つ間と、出なかったとき(exit 10)に見せる、その板の bootloader の出し方。`--wait` は 30 秒(スケッチに頼んだ後は少なくとも 15 秒、待つポートでは少なくとも 60 秒)。
  - **書いた後**: ドライブが 10 秒で消えないか、bootloader としてまた出てくれば exit 50(全部は受けなかったか、起動できるスケッチが無い)。写す途中でボードが居なくなれば、何 block まで書けたかを出して exit 40(書きかけのスケッチを bootloader が起動しようとして止まることがある。そのときは手で bootloader を出す)。同じ位置に別の USB device が出れば `running` は true、何も出なければ null(USB を使わないスケッチ)。読み戻す手段は無いので `verified` は null。JSON の `programmer` は `uf2`、`scope` は `sector`。`flash --probe ch32rv-uf2://…` は `boot uf2 flash --device <住所>` として書く。
- `boot dfu flash` の block 0: 像の最低番地(bin は `--at`、無ければ 0x08000000)。ArduinoCore-CH32RV の H41x は block 0 を走っているスケッチのリンク先の番地(既定 0x08000000、App Start で 0x08006000 / 0x08052000 / 0x0809E000)にし、device はそれを知らせないので、像の番地をそれとみなす。像はそこから平らに並べ、隙間は 0xFF。`--json` の `address` が block 0 の番地。
- `boot dfu` の `--device` に待つポート(`ch32rv-bootloader://WAIT_FOR_BOOT`)を渡すと exit 2(hint に `isp flash`)。
- **待つポート `ch32rv-bootloader://WAIT_FOR_BOOT`**(IDE のための住所。[freeze-decisions](freeze-decisions.ja.md) §2): 書き込みを押してから BOOT で入れる、ボードのブートローダーに書く。どのブートローダー(工場の USB ISP か、HID)かは口と `--chip` で ch32rv が決める: USB の周辺を持つチップは工場の USB ISP、持たないチップはソフトウェア USB の HID ブートローダー(下の `isp flash`)。`boot hid flash` に渡しても HID を待つ。
  - `isp flash --device ch32rv-bootloader://WAIT_FOR_BOOT`: 位置を決めず、走っているアプリにも probe にも頼まず(`--entry` は使わない)、ISP device を少なくとも 60 s(`--wait` がそれより長ければその長さ)待つ。最初に入り方を、10 s ごとに残り時間を stderr に出す。現れた 1 台に書く(2 台以上は exit 14、時間切れは exit 10)。`--chip` が USB の周辺を持たないチップ(DB の capabilities で USB の行が無い部品だけの名前。V002 / V003 / V004 / V005 / V006 / V007 / M007)なら、工場の USB ISP は無いので、代わりにソフトウェア USB の HID ブートローダー(rv003usb の 1209:b003、UIAPduino の 1209:b803)を待ち、`boot hid flash --device ch32rv-bootloader://WAIT_FOR_BOOT` と同じに書く(RAM の確認、2 台以上は止める、少なくとも 60 s 待つ、を含む。最初にその旨を 1 行 stderr に出す)。HID の経路はチップを確かめない。`isp info` / `verify` / `erase` / `config` / `reset` は、HID ブートローダーが書くことしかできないので、待つ前に exit 24。0.55.0 までは `isp flash` も exit 24 で、ArduinoCore-CH32RV は HID のボードだけ boards.txt で道具を `boot hid flash` に替えていた。`--transport uart` とは組めない(exit 2)。
  - `WAIT_FOR_BOOT` は大小を問わない。`ch32rv-bootloader://` の後ろがほかの語なら exit 2。debug probe は待つポートの候補にならない(probe は自分の住所で一覧に出るので、待つポートで probe に書くことはない)。

HID flashは、既定で`1209:b803`（UIAPduino）→`1209:b003`（rv003usb）の順に探索し、
64 byte page単位でpreverify・erase・program・read-back verifyを行ってuser appを起動する。
`--capture` / `--replay`もHID feature reportを含めて対応する。

bootloaderが見つからないときは、`--wait`の秒数(既定30、`0`で即exit 10)だけ200 ms間隔で探し直す。
1秒たっても見つからず、頼めるアプリも居なければ、待つことと入り方(RESETを押したままUSBを接続し、すぐ離す。押し続けると
hostが列挙をあきらめる)をstderrへ1回出す。IDEの出力欄にはこれしか出ないので、`--progress none`でも出す。
待っている間に現れた直後のopen失敗(OSがノードの権限を付ける前)も再試行する。期限切れはexit 10で、
同じ入り方をhintに出す。`--replay`中は待たない。始めから居たbootloaderとの通信の失敗は、1秒までは見直す(直前の書き込みを
断った後で、去るところのことがある)。

Linuxで位置の指定があるとき(IDEの`ch32rv-hid://`)は、その位置のsysfsだけを見る。全deviceの列挙は、USBのnodeが約200のPCで
1回0.3〜1秒を超える。hidapiのAPIは作るたびに全HIDを列挙するので、processに1つだけ作る。その間に再起動したボードは同じ
`/dev/hidrawN`で別のものとして戻ることがあるので、開く直前と直後に位置を見直し、同じ口でなければ居なかったものとする
(アプリに、bootloaderから読む128 byteのGET_REPORTを送ると、ArduinoCore-CH32RV 0.37.0までのソフトウェアUSBはHardFaultで止まる。アプリから読むのは64 byteまで)。

**アプリに頼んで bootloader へ入れる**: bootloader が見つからないとき(待つ間に現れたアプリにも。頼むのは 1 回の実行で 1 つの方法だけ)、ソフトウェア USB のアプリ(low speed で、名前 `CH32RV` の
DFU 1.1 run-time interface を持つもの。ArduinoCore-CH32RV の CH32RVSoftUsbDevice)が、位置の指定があればその位置に、無ければ
ちょうど 1 台居れば、その interface へ DFU_DETACH(`wDetachTimeOut` 1000)を送る。アプリは状態段の後に 10 ms の SE0 を出し、
BOOT 領域へソフトリセットして、同じ位置に `1209:b803` / `1209:b003` の bootloader が 0.4〜0.6 秒で出る。送れたら RESET の案内は
出さず、少なくとも 3 秒(`--wait` がそれより長ければその長さ)待つ。途中で失われた依頼は届いたものと区別できないので、0.5 秒
たってもアプリが居れば送り直す(合わせて 4 回まで)。3 秒たっても出なければ(bootloader の無い板もある)今までの hint(RESET)を
出す。アプリの USB ノードを開くので、Linux では udev の規則(`doctor --emit-udev`。DFU run-time interface を持つ device に、
VID:PID ではなく、クラス `fe` で名前 `CH32RV` の interface を持つ device だけに `uaccess` を付ける。DFU run-time のクラスだけでは他社の機器(キーボード・ドック・セキュリティキーなど)にも当たり、その生の USB を渡してしまうので名前まで見る。interface は device の `bind` の event から sysfs にあるので `add` 以外の event で当てる)が要り、開けなければ
その旨と規則の入れ方を出して RESET の案内に移る。DFU run-time が無く HID シリアル(usage page 0xFF32 / usage 0x52。ArduinoCore-CH32RV の
SerialSoftUSB)を持つアプリには、そのシリアルの CMD 'B' のフレーム(CMD、中身 `B`。番号は GET で取ったフレームからの再同期)を
SET する。SerialSoftUSB は SET の状態段を終えてから bootloader へ再起動し、返事のフレームは無い。rv003usb は SET を取りこぼす
ことがあるので、SET が失敗すれば 5 回まで送り直し、通れば頼めたとする。1 秒たってもアプリが居れば 1 回だけ頼み直す(合わせて
2 回。状態段の ACK が host へ届かなかった場合のため。アプリは次の SETUP でも再起動する)。HID シリアルの hidraw は udev の規則
(報告記述子の usage)で開け、開けなければ USB ノードの HID class の制御要求で送る。順は DFU_DETACH が先で、両方持つスケッチには
DFU_DETACH だけを送る。どちらも無いスケッチ(キーボードだけで DFU runtime を入れないもの)は入れられないので RESET の案内に
なる(その位置に機器が居れば、`the application at <位置> has neither a DFU run-time interface named CH32RV nor the HID serial`
と理由を先に 1 行出す)。

**任意 VID/PID 指定**: bootloader 系は vendor/build ごとに USB VID:PID が異なる(rv003usb/b003fun 系は既定 `0x1209:0xb003` だが、**UIAPduino は `0x1209:0xb803`** = ボードごとに変わる)。minichlink は PID をソースに **ハードコード**しており、UIAPduino に書くには PID を書き換えて **リビルドが必要**だった(参照: <https://qiita.com/tomorrow56/items/6cae8ddc7470cb64ad7d>)。ch32rv は同じ轍を踏まない:

- **known table**: UIAPduino(CH32V003・16KB・b003fun HID bootloader・`0x1209:0xb803`)とrv003usb (`0x1209:0xb003`)を既定で発見する。
- **`--usb-id <VID:PID>` 上書き**: known table に無い未知 PID でも、`--usb-id 1209:b803` のようにCLIからVID:PIDを直接指定して書ける(**リビルド不要の逃げ道**)。`boot hid flash` が受ける。
- 設計原則: **単一 PID をコードに焼き込まない**。発見は「known table + ユーザー指定 VID:PID」の二段で、知らない PID にも到達できる状態を既定にする。

### 4.9 db

```text
ch32rv db list [--family <f>] [--verified-only]
ch32rv db info <SKU>            geometry(page/fast/block)、領域、option layout、chip ID、生成元 revision、verified 根拠
```

- **`db list` / `db info`**(cmd_db.rs、デバイス不要)。生成済み DB(`crates/target/generated/skus.csv` を `include_str!` で埋め込み)を列挙/表示。`db list --family <f>` は family/SKU prefix で絞り込み、`--verified-only` は実機確認済みのみ。`db info <SKU>` は family/device_id/flash/sram/verified を表示。JSON 可。DB は `cargo xtask db-gen` が ch32-device-data(pinned)から生成し commit する(§4.3 target info の chip_id→SKU 解決、§4.3 option get の family-aware USER decode もこの DB を使う)。geometry は flash/sram に加え **page/fast erase・fast program・block erase**(`flash_geometry.csv`、`db info` で表示)。`db info` は **消去済み word の読み出し値**(`erased:` 行。系統 A `0xffffffff` / B `0xe339e339`)と **FLASH controller の書込方式**(`flash prog:` 行。`buffered`/`direct` + commit bit + buffer load 幅 + DB の confidence)も出す。`flash_controller_profile`(§4.2.1 の直接 controller 経路)は手写しを持たず**この DB から導出**する。cli テストは、実機で駆動している family について **DB 側に page 消去粒度・消去後の値・`conflict` でない書込手順が揃っている**ことを検査する(納品でどれかが欠けると `erase --range` / flash breakpoint が黙って無効化されるため)。方式・粒度が実機検証値と一致することは `ch32rv-flash` の単体テストで固定。

DB は ch32-device-data からの生成物で手書き YAML を持たない(architecture.ja.md §3)。device_id は WCH EVT の ChipID 一覧と実測だけから作られ(第三者 DB の ch32-data は使わない)、1 つに決まらない型番(例: EVT が 2 つ書く CH32V203F6P6)は ID 無しで載る。ID 無しの型番を `--chip` で指定すると family だけを照合する(書く前の ID 照合はできない)。`--db <path>` overlay で新 SKU を再ビルドなしに試せる。

### 4.10 capabilities / doctor / version / complete

```text
ch32rv capabilities [--probe <sel>] [--chip <sku>]   probe 型番 × probe FW × target family × operation の可否と理由
ch32rv doctor [--emit-udev]                          権限/udev、Windows driver binding、既知不良 FW、IAP 滞留、
                                                     target 電源/BOOT/配線の切り分けと次の一手。--fix は持たない(暗黙の sudo をしない)
ch32rv version [--json]                              tool 版 / git rev / contract 版 / target DB rev+hash / flash stub hash / build target
ch32rv complete <bash|zsh|fish|powershell>          補完スクリプトを stdout へ(clap_complete で clap tree から生成=CLI と常に一致)
```

操作 command は、その操作に要るものが無いと分かった所で exit 24 を返す(`capabilities` の判定とは別に、各コマンドが持つ)。`tool supports LinkE` の boolean は存在しない。

- **`capabilities`**: cmd_capabilities.rs。attach して **probe variant(LinkE/CH549/…)+ FW + target family/SKU/配線(DB)** を読み、operation ごとに可否+理由を出す(human 表 + JSON)。判定(`build_matrix`、単体テストあり): `connect`(**1線 target × CH549 = 不可**。CH549 は 1線 SWIO 非対応、`Variant` + debug_wiring から)、`flash`(family stub 有無)、`erase --range / flash-bp`(FLASH-controller profile 有無。page サイズ+方式を理由に表示)、`gdb HW breakpoints`(attach 時に動的検出=V4C/V4F は 4)、`monitor sdi`(**LinkE 限定**)、`monitor dmdata`(任意 probe)、`recover power-off`(**LinkE/LinkW 限定**=target 電源制御)。**2 モード**: `--chip` 無し=attach して live target を判定、`--chip <SKU/family>` 有り=**probe info のみで静的判定(target 未接続でも可=pre-flight プランナ)**。static は probe を attach せず `probe_info()` で variant/FW を取り、`--chip` を family_byte(`family_byte_from_name`)+ series/配線(DB)へ解決。実機検証: L103(LinkE)全 yes、**V103(CH549 probe)は sdi/power-off が NO**、V003(LinkE,1線)connect yes、**静的 `--probe <CH549> --chip CH32V003` が target 未接続で `connect NO`(1線×CH549)を予測**、未知 `--chip` は usage error。

### 4.11 arduino

IDE が起動する機械向けのコマンドなので、`ch32rv --help` の一覧には出さない(`ch32rv arduino --help` は説明を出す)。discovery と monitor は stdin から命令を待ち続けるので、手で起動すると返ってこない。

```text
ch32rv arduino discovery       Pluggable Discovery protocol(stdio JSON)。WCH-Link を wchlink://<serial>、
                               OEP の probe の口を oep://<probe>/<port>(名前つきの口が無い probe は oep://<probe>)、
                               board 自身の HID の口(HID シリアルのアプリ / rv003usb 系の HID bootloader)を
                               ch32rv-hid://<bus>-<ports>、
                               CH32RV のアプリを ch32rv-app://<serial>(無い・重なるなら usb-<bus>-<ports>)、
                               factory ISP bootloader(1a86:55e0)を ch32rv-isp://<bus>-<ports> で出す。
                               加えて、何もつながっていなくても、待つポート ch32rv-bootloader://WAIT_FOR_BOOT
                               (protocol ch32rv-bootloader、label "USB bootloader (waits for BOOT)")をいつも出す
ch32rv arduino monitor [--protocol <p>]
                               Pluggable Monitor protocol(stdio JSON)。--protocol は serial / wchlink / oep /
                               ch32rv-app / ch32rv-isp / ch32rv-hid / ch32rv-iap / ch32rv-ota / ch32rv-bootloader。serial port・wchlink://・oep://・ch32rv-app:// の port を受け、
                               source を双方向に wrap する
ch32rv arduino size <elf> [--warn-data-percentage <N>]
                               platform.txt の recipe.advanced_size.pattern 用。ELF を読むだけで、probe も target も要らない
```

Arduino 専用の書き込みロジックは持たない。recipe は §5 の通常 command を呼ぶ。

- **size**: スケッチの使用量と上限を 1 行の JSON で stdout に出す(arduino-cli 1.5.1 の `sizer.go` が読む形)。値は core の linker script が ELF に置く絶対シンボル `_ch32rv_size_program` / `_ch32rv_size_program_max`(flash)、`_ch32rv_size_data` / `_ch32rv_size_data_max`(RAM の静的な使用量)で、ch32rv は計算しない。arduino-cli は、2 つのメニューが同じ `upload.maximum_size` を設定するとどちらが勝つかがビルドごとに変わる([core] の実測)ため、リンカの決めた上限をそのまま出す。
  - `output` の文言と `severity` の判定は arduino-cli の標準の検査と同じ: 上限を超えたら `error`(`error` に 1 行の理由)、RAM が `--warn-data-percentage`(既定 75。`build.warn_data_percentage` を渡す)% を超えたら `warning`、ほかは `info`。文言は英語だけ(標準は arduino-cli の言語に従う)。`error` でも JSON を出して exit 0(ビルドは arduino-cli が止める)。
  - シンボルが 1 つでも無い、上限が 0、ELF でない、読めないときは exit 2 で理由を stderr に出す。標準の検査は大きさが取れなくてもビルドを通すが、advanced では道具の失敗がそのままビルドの失敗になる。
- **discovery**: HELLO/START/LIST/START_SYNC/STOP/QUIT。**START_SYNC は増減を知らせる**: 何も開かずに分かるポート(WCH-Link、HID / ISP の bootloader、CH32RV のアプリ、待つポート)をすぐに `add` で出し(arduino-cli は書き込みの port を 1 秒しか待たず、知らない port は protocol `serial` で出ていくため)、OEP の probe のポートはラベルを読めたものから足す(同時に読むのは 2 台まで。Linux は hidraw を 1 つずつ、1 つ 50 ms で開き、その間はほかの hidraw への書き込みも待つので、13 台を同時に始めると最後の 1 台を開くまで 1 台も出なかった。約 200 node の混んだ PC で、すぐ分かるポートは 0.2 秒以内、13 台は約 0.3〜1.2 秒。何も返さなかった probe は 30 秒後に読み直す)。その後 1 秒ごとに USB を列挙し直して、来たポートを `add`、消えたポートを `remove` で出す(説明が変わったポートは `remove` して `add`)。STOP / QUIT で止める。arduino-cli と IDE 2 は sync mode では LIST し直さないので、0.35.4 までは開始の後に現れた device(BOOT で出した ISP / HID の bootloader、挿した probe)が IDE に出なかった。USB の列挙は何も開かない。USB の OEP の probe のラベルは、現れたときに 1 回だけ読む(serial port を開くので)。ネットワークの OEP の probe は 15 秒ごとに探す。CH32X035 を ISP に入れて確かめた(開始の後に `ch32rv-isp://3-3.2` が `add`、bootloader が抜けると `remove`)。**USB descriptor だけから列挙**し AttachChip しない(同一 probe への upload/monitor 中でも乱さない。LinkE の attach は target のクロックを組み替える)。**普通の serial port は開かない**(組み込みの serial discovery が出す)。START_SYNC は現在の port を `add` で一度出す(hotplug の監視は持たず、IDE の再 LIST に委ねる)。**IDE より長く残らない**: stdin は別の thread で読む。stdin が閉じても(arduino-cli が終わったか落ちた)読んだ行には答えるが、閉じた後に 1 つのコマンドが 30 秒を超えて終わらなければ(probe や USB で止まった LIST)、プロセスを終える。arduino-cli 自身は QUIT の 5 秒後に kill するので、これは arduino-cli が kill せずに消えたときのため。止まった LIST が port を持ったまま何時間も残った(serial の `flush()` の `tcdrain()` が戻らなかった、979c41e)。**一覧の USB の列挙は 1 回**: LIST と `probe list` は 1 回の列挙を使い回す(USB の device が約 200 台の台で、1 回の LIST が 49 回列挙して 18〜30 秒かかり、arduino-cli の LIST の待ち 10 秒を超えていた)。
- **ネットワーク越しに書けるボード**(`ch32rv-ota://<ip>[:port]`、protocol `ch32rv-ota`、label `<名前> at <ip>`、properties の `name`・`series`・`chip`・`auth`(yes / no)・`capacity`): `ota list` と同じ HELLO で探す(300 ms)。START_SYNC では、開始の時に USB の列挙と並行に 1 回、その後は 5 秒ごと。3 回続けて答えなければ `remove`(書き込みの後の再起動は約 4 秒)。espota のボードは arduino-cli の mDNS の discovery が protocol `network` で出す。
  - `wchlink://<serial>`: protocol `wchlink`、properties に serial / vid / pid / mode。Windows で device に ch32rv が開けない driver が付いている Link(usbipd の stub など)は、label を `WCH-Link <serial> (cannot open: driver <name>)` にし、properties に `driver` を足す(一覧からは消さない)。実機確認(Windows): usbipd で WSL に attach 中の LinkE 7 台がすべて `WCH-Link <sn> (cannot open: driver VBoxUSB)`(usbipd-win の stub は `VBoxUSB` の名で見える)。 列挙は USB を開かないので、udev のルールの無い Linux でも `wchlink://` は出る。OEP の probe は口のラベルを読むのに serial port を開くので、この利用者に読み書きの権限が無ければ(開かずに `access(2)` で調べる)、unit だけを `oep://<unit>` で label `OEP probe <unit> (no permission: udev rules missing)`、properties の `error` を `permission`、`fix` に直し方(下)を入れて出す(以前は一覧から消え、probe が無いように見えた)。
  - **権限の無いとき**: WCH-Link の USB や OEP の probe の serial port を開けないエラーは、Linux では直し方をそのまま添える。ch32rv はこの実行ファイルの絶対パスで書く(IDE や core の ch32rv は Arduino のパッケージの中にあって PATH に無いので、`ch32rv` だけでは見つからない)(`<path>/ch32rv doctor --emit-udev | sudo tee /etc/udev/rules.d/60-ch32rv.rules`、`sudo udevadm control --reload-rules && sudo udevadm trigger`、probe を挿し直す)。`auto` の monitor は、Link のデバッグの経路が開けなくても UART だけで開き、warning の行で原因を言う。udev のルールは WCH-Link と OEP の probe の tty にも `uaccess` を付ける(`dialout` に入っていない利用者も、席に座っていれば開ける)。
  - `oep://<probe>/<port>`(oep-spec host ガイド §5.3): OEP の probe(`is_oep_device` = USB ID 1209:4F45 の device。oep-transports §3)の口ごとに 1 つ。口は probe に保存した label `S.N`(`S.swdio` / `S.swclk` / `S.swio` / `S.nrst` / `S.rx` / `S.tx`)の `S` で、名前つきの口が無い probe は probe 自身の `oep://<probe>` で出す(線は `--pins` で指す)。`<probe>` は USB の serial(= OEP の unit_id。serial の無い device だけ位置)。attach しないので target は出さない。label は lock 無しで読む(その port のブローカーが動いていればブローカー経由、ここでは起動しない。無ければ HID、vendor bulk、CDC の順に短く開く(HID は他の道具と取り合わない)。応答待ちは 0.3 秒)。読めなければ前回の一覧(runtime dir の `<key>.ports.json`)。properties に vid / pid / port_name(`oep://<probe>` では null)/ port。普通の serial port は開かない。
  - `ch32rv-hid://<topology>`(protocol `ch32rv-hid`): board 自身の HID の口を、USB の位置で 1 つの port に出す。スケッチの間はソフトウェア USB のアプリ(low speed で名前 `CH32RV` の DFU run-time を持つもの。ArduinoCore-CH32RV の CH32RVSoftUsbDevice。`ch32rv-app://` には出さない)か HID シリアル(§4.5 `--source hid`。usage page `0xFF32` / usage `0x52`)を持つアプリで、label は `<product 文字列> (USB <位置の末尾>)`(product が無ければ `CH32RV software USB`。0.52.0 までは `HID serial <topology>` で、HID シリアルの無いスケッチは出なかった)、ブートモードの間は rv003usb 系の HID bootloader で label `HID bootloader <topology>`。bootloader は `1209:b803` / `1209:b003`、または報告記述子で見分ける(最上位が Usage Page Generic Desktop `0x01` / Usage `0xff` で、report ID `0xaa` の Feature を持つ。開発用の VID:PID で作った bootloader も当たる)。どちらも同じ位置に出るので、書き込みでアプリと bootloader が入れ替わっても IDE の選んだ port は変わらない。properties に mode(`app` / `bootloader`)・vid / pid(今の device のもの)・topology。位置は OS の対応で引く: Linux は hidraw ノードの sysfs、Windows は HID の collection の devnode の親(USB device、composite なら MI_xx の機能の上)の instance ID を nusb の USB device と突き合わせる(0.48.0 までは Windows でも「同じ VID:PID の HID の口と USB device が 1 台ずつ」のときだけ決め、試しの 1209:0001 のほかの機器がつながっていると port に出なかった)。対応の無い OS(macOS)は今までどおり 1 台ずつのときだけ。決められないものは port に出さない。`ch32rv monitor list` が HID シリアルと記述子で分かる HID bootloader を、hidapi の path・VID:PID・usage・位置(port の住所)、位置が無ければその理由つきで出す(`--json` は `result.hid`)。
    - 書き込み(`boot hid flash --device ch32rv-hid://<topology>`): その位置に bootloader が居れば書く。DFU run-time のあるアプリが居れば DFU_DETACH で bootloader へ入れ(§4.8 の「アプリに頼んで bootloader へ入れる」)、同じ位置に出たら書く。3 秒たっても出なければ(出荷時の bootloader は留まらない。bootloader の無い板もある)、待つポートと同じく RESET の案内を出し、少なくとも 60 s 待つ(bootloader の無い板はデバッグプローブで書く、と添える)。
    - monitor(`--protocol ch32rv-hid`): source は `hid` だけ(ボーレートなどは出さない)。その位置の HID シリアルを開く。居ない間(bootloader の間、抜かれた間)は 300 ms ごとに探し直し、1 回だけ `[ch32rv monitor] waiting for the HID serial at <topology> …` の行を出す(その間の入力は捨てる)。応えなくなって 3 秒で落として探し直す。8-1 で、開いたまま `boot hid flash --device ch32rv-hid://…` をはさみ、書き込みの後も同じ monitor で echo が返った。
- **monitor(ArduinoCore-CH32RV `docs/oep-workflow.ja.md` §6)**: platform.txt の `pluggable_monitor.pattern.<protocol>` に登録し、protocol を `--protocol` で渡す(既定 `serial`)。arduino-cli 1.3.1 は DESCRIBE の `protocol` を port の protocol と照合し、違うと OPEN の前に止まる(ArduinoCore-CH32RV の実測)。
  - **DESCRIBE**: キーは `port_description`、列挙の値は `value`(arduino-cli が読むキー)。設定は `source`(label「Monitor Source」)/ `baudrate`(「Baud Rate (UART)」)/ `dtr`(「DTR (UART)」)/ `rts`(「RTS (UART)」)の 4 つだけ(2026-11-26。label は ArduinoCore-CH32RV のツールメニューと利用者向けの表示にそろえた)。
    - `source`(表は docs/freeze-decisions.ja.md §3。先頭が既定):

      | protocol | source |
      |---|---|
      | `serial` | `auto`、`uart`、`sdi`、`dmdata`、`dmseq`、`rtt`、`fixture-uart` |
      | `wchlink` | `auto`、`uart`、`dmdata`、`dmseq`、`sdi`、`rtt` |
      | `oep` | `auto`、`dmseq`、`dmdata`、`sdi`、`fixture-uart`、`rtt` |

      `wchlink` の `uart`(既定)は、その Link の CDC(`probe list` の `ports` と同じ逆引き)を `serial` の `uart` と同じに開く(attach も lock もしない)。`fixture-uart` は無い。`ch32rv-app` / `ch32rv-isp` / `ch32rv-iap` / `ch32rv-ota` / `ch32rv-bootloader` の source は `serial` と同じ並び。`ch32rv-hid` は `hid` だけ。`ch32rv-isp`・`ch32rv-ota`・`ch32rv-bootloader` の OPEN は、見るものが無いと断る。`--protocol` はこの 9 つだけを受け、ほかは usage(exit 2)。
    - `baudrate` / `dtr` / `rts`: `uart` 用。値と既定は組み込みの serial-monitor と同じ(9600、on、on)。他の source でも受けて無視する。開いたまま変えるとすぐ効く。
    - `chip` / `speed` は出さない(0.35.1 までは出していた)。IDE 2 は一度出された設定を pluggable-monitor-settings.json に値の一覧ごと保存し、開くたびに送り返して板の既定より優先する(arduino-ide#2988)。画面にも出ず、core も渡さない設定は、古い値で固まるだけだった(保存された型番は、板の Part Number を変えた後の OPEN を失敗させた)。CONFIGURE で送られてきた `chip` / `speed` は受けて無視する(そうした保存のファイルでも開ける)。照合と debug の速さには、コマンド行の `--chip` / `--speed` が効く。
  - **OPEN の address**: `wchlink://<serial>`、`oep://<probe>[/<port>[/<target>]][?via=<経路>]`(`--probe` と同じに解く)、または serial port の path(`--probe` と同じ逆引きで WCH probe を引く)。probe の無い素の serial port は `uart` だけが使え、他の source は OPEN が error。解決・source の open・TCP 接続までを OPEN の中で済ませ、失敗は OPEN の error(arduino-cli は exit 1 で message を出す)。
  - **source**: `uart` = serial port の素通し(双方向、serialport crate で排他 open)。`sdi` = DMI で SDI の郵便受けを読む(受信のみ。OEP の probe では probe の console の sdi)。`dmdata` / `dmseq` / `rtt` = attach して DMI で(双方向)。開いたまま `source` を変えると同じ TCP のまま backend を替える。
  - **`fixture-uart`**: OEP の probe の fixture の UART(`oep.fixture.uart`)。`baudrate` を configure で送る(開いたまま変えるとすぐ効く)。`wchlink://` の port には出さない(CONFIGURE が unknown source)。WCH-Link の CDC を `serial` で開いた port では、選べるが OPEN が error。
  - **`oep://<probe>/<port>`**(protocol `oep`): source は上の表のとおり。その口の label が名指すピンで attach する(下の「口の選び方」)。
  - **OEP の probe**: WCH-Link のものでない serial port で debug の source(sdi / dmdata / dmseq)を選ぶと、その port の probe のブローカー(docs/oep-host.ja.md §7.2、無ければ起動)の client として `oep.target.console` を開く(止めずに attach し、最後の reset の mark から読む。入力は console write)。**`rtt` は ch32rv が host 側で行う**: OEP の console の方式に RTT は無いので、ch32rv が probe の riscv-dm の上で、WCH-Link の時と同じく RAM の control block を探し、poll のたびに hart を一瞬止めて ring を読み書きする(止める / 走らせるは probe の op、RAM は block 読み。poll は 50 ms ごと)。CLI の `monitor --source rtt` も同じ。`uart` は OEP の probe の source ではない(CLI の monitor は exit 24 で、`--source` を省く(target の console)か dmseq / dmdata / sdi / rtt / fixture-uart を案内する)。CLI の monitor は `--source` を省くと、OEP の probe では dmseq の console を読む(mechanism は host が選ぶ)。`chip` は attach で読む chip id と照合する。WCH-Link ではないので attach のクロックの注意は出さない。`uart` は OEP の probe でも port の素通しのまま(知らない port に confirm を送らない。OEP の UART bridge の probe は、session の無い間は bind したストリームを port に生で流す)。 同じ probe で monitor を 3 つ同時に開き(`fixture-uart`、`dmseq`、`rtt`)、15 秒の間 3 つとも同じ行が 30 回ずつ欠けずに届いた(ESP32-P4 の probe の先の CH32X035F8U6、ArduinoCore-CH32RV の確認、2026-11-25)。`rtt` の poll(hart を一瞬止める)と `dmseq` はこの長さでは干渉しなかった。郵便受けを使う `sdi` / `dmdata` / `dmseq` は同じ DATA0 / DATA1 を使うので、同時に読めるのはそのうち 1 つ(違う方式で開くと何も届かないだけで、target は止まらない)。
  - **終わり方**: **stdin の EOF で必ず終わる**(arduino-cli は CLOSE / QUIT を送らずに死ぬことがあり、tool は別のプロセスグループなので killpg も届かない)。開いた後に続けられなくなったとき(読み書きの失敗、切り替え先の source が開けない)は `\r\n[ch32rv monitor] stopped: <理由>\r\n` を data として送ってからプロセスごと終わる(arduino-cli は tool の stderr を見せないため)。終了コードは、開けなかったとき 11(port が見つからなければ 10)、開いた後に続けられなくなったとき 40。arduino-cli 自身は tool の終了コードによらず exit 0 で終わる(1.5.1 で確認)ので、arduino-cli 越しに呼ぶ側は `stopped:` の行で見分ける。
  - **probe が使用中のとき**: ほかの session(別の host の道具、別の版の ch32rv)や、WCH-Link を直接使っている ch32rv が probe を持っていて開けなければ、**`--lock-timeout` で諦めずに、空くまで待つ**(monitor は長く開いておくものなので)。1 回の試しが `--lock-timeout`(既定 10 秒)で、最初に開けなかったとき `[ch32rv monitor] waiting: <だれが使っているか>; the output follows when it is free` を data で 1 行流し、OPEN がまだなら OK を返す(相手が替わったときだけ、もう 1 行)。空いたら開いて流し始める。`source` を開いたまま変えたときも同じ。CLI の `monitor` は待ち続けず、`--lock-timeout` の後に exit 13。待っている間に始まった別のコマンドは、自分の `--lock-timeout` を最後まで待つ。
  - **OPEN の返事**: arduino-cli は OPEN の返事を 10 秒待ち、返事のあとに TCP の接続を受ける(listener は OPEN を送る前に作る)。ch32rv は source を開く前に TCP をつなぎ、7 秒以内に開けばそのとおり返事をする(開けなければ OPEN の error)。7 秒を過ぎたら OK を返し、`[ch32rv monitor] still connecting to the target; its output follows when it answers` を data で流して開き続ける。開けたら流し始め、開けなければ `stopped: <理由>` を流して終わる。書き込みの直後に target が USB を列挙している間の OEP の attach で、10 秒を超えたことがあった(CH32H417、2026-11-14)。
  - **QUIT の返事**: arduino-cli(1.3.1)は QUIT の返事を 250 ms だけ待ち、返事の有無によらず process を止める(CLOSE は 5 秒、ほかは 10 秒待つ)。そのため QUIT は先に返事をしてから後始末をする。後始末(detach、program の起動し直し)は、その前に来る CLOSE で済ませる。
  - **記録(`CH32RV_MONITOR_LOG=<file>`)**: 受けた命令(`<`)、返事(`>`)、session の出来事(開く、開けない、backend が抜けた理由、process の終了)を、時刻と PID 付きで 1 行ずつ追記する。arduino-cli が `timeout waiting for message` で止まったとき、どの命令に返事が無かったかを見るためのもの(arduino-cli は tool の stderr を誰にも見せない)。
  - **attach のクロックの注意**: attach する source(uart 以外)を開いたとき(OPEN と、開いたままの切り替え)に、`[ch32rv monitor] attaching may have changed the target clock (UART baud rate, millis, timers); reset the board to run at its own clock` を data の行で流す。`monitor` の warning `attach-reclocks-target` と同じく、全 target に「可能性」として出す(IDE の利用者が読むのはモニタの窓だけのため)。reset して離す設定(on-close)は無い。
  - **lock**: attach する source(sdi / dmdata / dmseq / rtt)は probe 単位の lock を持つ(開いている間の flash は待つか exit 13)。`uart` は lock を取らない(CDC だけを使い、tty は排他)。
  - 実機検証(WCH-LinkE fw 2.22、arduino-cli の代わりに protocol を話す試験 script): V006(K8U6)の SerialEcho を `uart` 115200 で往復、V203 の HelloSDI を `sdi`(serial port 経由・`wchlink://` 経由とも)、L103 の HelloDMDATA を `dmdata` で往復(小文字が大文字で戻る)、開いたままの `dmdata` → `uart` の切り替え、素の serial port(CH343)で `sdi` へ切り替えて理由の行を送って終わる、`chip` の不一致で OPEN が error、stdin の EOF で 0.1 秒以内に exit 0、開いている間は 2 つ目の open が EBUSY。`ch32rv-hid://` は上(UIAPduino 8-1)。 `wchlink://` の `uart`(既定): ArduinoCore-CH32RV が 0.33.0 を取り込んだ試験で、V307 の LinkE(38EF8F06BDC2)に `wchlink://` で書いたあと `arduino-cli monitor -p wchlink://38EF8F06BDC2` でスケッチの `Serial` の行が届いた(2026-11-24)。

### 4.12 broker と OEP の probe

```text
ch32rv broker endpoint --probe <sel> [--json]   その probe のブローカーの待ち受け(封筒の result = {"endpoint":"127.0.0.1:<port>"|null,"pid":…,"transport":"vendor-bulk"|"hid"|"serial"|"wchlink","version":"<版>","implementation":"ch32rv","file":"<oep/brokers/<unit_id>.json の場所>"|null})
ch32rv broker serve --probe <sel>               ブローカー本体(利用者向けではない。client が切り離して起動する)
```

- **ブローカー**(docs/oep-host.ja.md §7.2): probe ごとに 1 つの、誰の子でもないプロセス。probe の transport と session を持ち、ch32rv のコマンドと pytest の `oep_host` は 127.0.0.1 の TCP で OEP を話す client になる。client の session の要求はブローカーが自分で答え、残りは 1 回の pipeline にまとめて probe に送る。接続と plan は client ごとの台帳に持ち、抜けた client の分だけ外す。最後の client が抜けてから 3 秒で終わる(IDE がモニターを閉じてからアップロードを始めるまでの間を保つ)。起動の取り合いは flock で 1 つに(unit_id のある probe は OEP 共通の `oep/brokers/<unit_id>.lock` も)、待ち受けは oep-spec の host ガイド §7.2 の `oep/brokers/<unit_id>.json`(0600。unit_id で名指せない probe は runtime dir の内部の記録)。
  - **公開の口**: `broker endpoint --json` の `result`(`endpoint`、`pid`、`transport`、`version`、`implementation`、`file`。ブローカーが動いていなければ `file` 以外は null)、host ガイド §7.2 の `oep/brokers/<unit_id>.json` と `.lock`(OEP の取り決めで、どの道具も読む)、そのブローカーの TCP(127.0.0.1、素の OEP)。runtime dir のファイル(`.broker.json`、`.status`、`.broker.lock`、`.sid`、`.broker.log`、`.ports.json`、`.unit`、`<key>.lock`)は内部のもので、名前も中身も約束しない。
  - **ロック**: ブローカーのロックは 1 つ。ch32rv の道具は、open に名前つき拡張 `oep.probe.share`(host ガイド §7.1、critical)を付けて相乗りする(monitor、gdb、flash を同時に使える)。ほかの道具も同じ拡張で相乗りできる。拡張の無い OEP の host には、1 つの probe として core のとおりに答える(相乗りの間は locked、force なら相乗りから奪う。詳しくは docs/oep-host.ja.md §7.2)。
  - **版**: ブローカーは記録の `implementation` に `{"name":"ch32rv","version":"<版>"}` を書く。ch32rv の client は、名前と版の両方が自分と同じブローカーとだけ話す(ほかの実装のブローカーも、別の版の ch32rv と同じに扱う)。合わなければ §3.7 の「別の版の ch32rv のブローカー」のとおり待って exit 13。この PC のブローカー自身を `oep://<unit_id>?via=tcp:127.0.0.1:<port>` で名指したときも、その port の記録で決め、別の版ならすぐ exit 13。WCH-Link を借りる直接のコマンド(flash など)も同じ。一覧(`probe list`、`arduino discovery`)は別の版のブローカーにはつながず、ブローカーが無いときと同じに扱う。confirm の答えには版を付けない(confirm の答えは 64 byte に収まる、oep-core §7.1)。ch32rv の外の利用者には、WCH-Link のブローカーは fn 0 の describe の `firmware` に `ch32rv-broker <版> protocol <番号>` と書く(WCH-Link を OEP の probe として見せているのはブローカー自身なので)。OEP の probe の前のブローカーは中継なので、`firmware` は probe のものをそのまま返す。
  - **OEP の probe**: どの経路(`oep://` のどの `via` も、serial port の path も)でも、OEP の probe を使うコマンドはすべてブローカーを通る(無ければ起動する。どの経路でも同じ振る舞い)。`oep://` の probe のブローカーの key は経路によらず unit_id(この PC での持ち主は 1 つ)。ブローカーは住所の `via` を守って probe を開き、開いたら describe の unit_id が住所の `<probe>` と同じかを確かめ、違えば使わない。`via` 無しか `via=net` のブローカーは起動のたびに DNS-SD で引き直す(Wi-Fi に入り直してアドレスが変わっても追う)。この PC の ch32rv のブローカー自身の `127.0.0.1:<port>` を `via=tcp:` で名指したときだけ、ブローカーを重ねずに直接つなぎ、その接続で unit_id を確かめる。WCH-Link のブローカーの unit_id は Link の serial(小文字)なので、`oep://<Link の serial>?via=tcp:127.0.0.1:<port>`(`<port>` は `broker endpoint --json` の `endpoint`)で名指せる。
  - **WCH-Link**: ブローカーの裏に置け、OEP を Link に写す(attach は AttachChip、riscv-dm は DmiOp / Debug Module、console は dmdata / dmseq の mailbox をブローカーが poll する)。`arduino monitor` の dmdata / dmseq は LinkE でもブローカー経由。verify / read / reset / target info は、その Link のブローカーが動いていればブローカーを通り、動いていなければ直接開く。flash は、ブローカーが動いていれば Link を借りて(`io.github.ch32-riscv-ug.wchlink` の lend / reclaim。貸している間ブローカーは console の手元の出力だけを答える)直接の経路(WCH の stub)で書き、終わったら返す。uart は CDC だけを使いブローカーに触れない。それ以外で Link を直接開くコマンド(probe info / mode / power / firmware、target option / protect、dbg、erase、recover、capabilities、write、run、monitor の sdi / rtt)は、ブローカーが動いていれば flash と同じく Link を借りて使い、終わったら返す。**貸している間は誰も console を汲まないので、その間に target が出した出力は落ちる**(dmseq の target は答えが無いと待ってから捨てる)。**gdb はブローカーの client**: ブローカーが動いていれば Link を借りずにブローカー経由で attach し(monitor の接続を共有)、gdb の間も console は流れ続ける(target が止まっている間は出力が無いだけ)。ブローカーが無ければ直接開く。
  - gdb は止めた時の DATA0 / DATA1(DM の console の mailbox)を覚え、走らせる直前に戻す(register の読み書きは DATA0 を通るので、残った値で dmseq が止まるのを防ぐ)。OEP の probe では、走らせるのに probe 自身の resume を使う(probe は host が raw DMI を書いてから自分で resume するまで console の poll を止めるので、DMI で走らせると console が止まったままになった。X035 治具で実測)。
  - 後始末の flash breakpoint の復元は、hart が走っていれば止めてから行い、走らせ直す(continue 中に GDB が切れた session で `ebreak` が flash に残った。V203 で実測)。戻せなかった page は警告する。
  - 実機確認: X035 治具(OEP、vendor bulk)と LinkE→V203 のブローカー経由で、monitor(dmseq)を開いたまま riscv-none-elf-gdb の break / step / メモリの読み出し / detach が通り、monitor は gdb の後も流れ続けた。trigger の無い石の flash breakpoint は、page を書くのが走らせる直前だけになり、gdb の既定の応答待ち 2 秒のまま使える(2026-12-29、V003 / V006 / V103 / V203。`tests/bench` の gdb も既定のまま)。
- **OEP の probe で使えるコマンド**: `flash`(ch32rv の RAM loader)、`verify`、`read`、`reset`、`target info`、`gdb`(§4.6。止めずに attach し、GDB がつながったら止める。終わったら flash の breakpoint を外し、止まっていれば走らせてから detach)、`arduino monitor`(console / fixture-uart)、`arduino discovery`(`oep://`)。`--probe` は `oep://<probe>[/<port>[/<target>]][?via=<経路>]`(§3.4)、または WCH-Link のものでない serial port の path。**TCP の probe の発見(oep-spec transports §3)**: TCP で待ち受ける probe は DNS-SD の `_oep._tcp` を mDNS で名乗る(TXT `unit_id=`、port は SRV)。ch32rv は 1 回の問い合わせ(224.0.0.251:5353 へ、unicast で答えを受ける。IPv4 だけ)を、IPv4 のすべての口からそれぞれ出して引く(Windows では 0.0.0.0 のソケットだと WSL などの仮想アダプタから出て、Wi-Fi の probe に届かない。Windows で ATOM の probe を見つけて確認済み)。USB に無い probe の `oep://<unit_id>/<port>` と `?via=net` はこれで見つけ、開いた後に describe の unit_id が同じときだけ使う。`probe list` は USB にもある probe に `tcp`(`<address>:<port>`)を足し、ネットワークだけの probe を `network` に出す。`_oep._tcp` は IANA に登録しない名前で他のサービスも名乗りうるので(oep-spec host ガイド §4.1)、名乗った unit_id に短い confirm と describe で答えたものだけを出し、ほかは警告 `oep-tcp-unverified` をつけて除く。`arduino discovery` はネットワークだけの probe の口も `oep://<unit_id>/<port>` で出す(properties の `tcp`)。mDNS は同じリンクの中だけなので、NAT の裏(WSL 2 の既定、VM)では見つからない: そのときは `oep://<unit_id>/<port>?via=tcp:<host>:<port>` で名指す。target の family は attach で読む chip id から引く。
  - **口の選び方**(oep-spec host ガイド §5.3 の解決): attach せずに分かること(probe の unit_id、保存した label が名指す口の名前)だけで 1 つに絞り、残りが 1 つでなければ止める。家系(`--chip`)で口を選ぶことはしない(家系は、口の label から wire が決まらないときに wire を決めるのにだけ使う)。 `arduino monitor` の家系はコマンド行の `--chip` だけ(DESCRIBE の `chip` は外した)なので、IDE から使う口は label で wire を決めておく(1 線は `S.swio`、2 線は `S.swdio` と `S.swclk`)。label で決まらない口に 1 線と 2 線の両方を試すことはしない。label の無い線は、コマンド行の `--pins` で使う(配線を確かめる前の最初の接続や、一時的な配線の実験)。
    - `oep://<probe>/<port>`: その口。その名前の口が無ければ exit 10(口の一覧つき)。
    - `oep://<probe>` だけ: probe 自身を指す。「どれでも」を表す書き方は無い。候補が 1 つのときに口を省くのは、この道具の便利さ(host ガイド §5.3 が許す)。
      - 名前つきの口がちょうど 1 つなら、そこを使う。
      - 名前つきの口が無ければ、`--pins` で線を指す(無ければ exit 2)。
      - 2 つ以上なら exit 23(一覧つき)。
    - `oep://<probe>/<port>/<target>`(target は `<family 小文字>-<UID の 16 進>`): その口で作業に使う接続を作り、書き込みなどの前に同じ接続で UID を読んで照合する。違えば何もせず exit 23。
    - アドレスではない serial port の path は、口が 1 つならそこを使い、2 つ以上なら一覧つきで exit 23。
    - wire は口の label で決める(`S.swio` があれば swio、`S.swclk` があれば rvswd)。決まらなければ `--chip` の家系から。ピンはその口の `S.swdio` / `S.swclk` / `S.swio`。probe が組を 1 つだけ許す wire はピンを付けずに attach し、host がピンを選ぶ wire で label が無ければ「ピンを名指して」と止める(scan で組を探すことはしない)。fixture の UART は `S.rx` / `S.tx`、NRST は `S.nrst`(口が 1 つなら素の `nrst` も、最後に firmware の label)。
    - rvswd の線の休ませ方(oep-spec oep-if-debug §3): `--chip`(またはアドレスの target)が CH32L103 なら idle_clock low を明示する。指定が無ければ probe が決め(設定 `channel.{}.rest`、無いか auto なら target_id の系統)、attach の応答の休ませ方を読む。L103 なのに low でない接続(設定で自動を切った probe や古い firmware)は、low を明示して attach し直す。

### 4.13 ota(ネットワーク経路)

```text
ch32rv ota flash <FILE> --device <住所> [--format auto|elf|hex|bin|uf2] [--password <P>] [--host-port <PORT>] [--erase sector|keep-store] [--unprotect]   --erase chip / none は exit 24
ch32rv ota list [--port <PORT>] [--wait <MS>]
```

走っているスケッチが、自分を置き換える像をネットワーク越しに受ける。方式は `--device` の住所で決まる(`--probe` は exit 2)。

| 住所 | 方式 |
|---|---|
| `ch32rv-ota://<host>[:port]`、または `<host>[:port]` だけ | ArduinoCore-CH32RV の UDP 方式(`CHO1`)。UDP だけで、PC が進める |
| `espota://<host>[:port]` | arduino-esp32 4.0.0 の `espota.py` と同じ方式。UDP で誘い、ボードが PC の TCP の口に繋いでくる |

- port は省くと 3232。`<host>` は IP アドレスか名前(IPv4 を先に使う)。
- 像は code flash の先頭(0x08000000)から始まるもの。ほかの番地から始まる像は exit 2。
- `--password` か環境変数 `CH32RV_OTA_PASSWORD`(プロセスの一覧に出ない)。空文字は「無し」(IDE の recipe が空の欄をそのまま渡せるように)。求められたのに無い、または違えば exit 15。
- UDP 方式は、書く前に HELLO で型番・空き・パスワードの有無を聞く。`--chip` と型番が合わなければ exit 23(規則は §3.1「型番の照合」)、空きに入らなければ exit 24。像が名乗る対象(§3.1「像の対象」)とも照合する(合わなければ exit 23)。どちらも無ければ `image-chip-unknown` の warning を出して書く。espota はボードの型番が分からないので、`chip-unchecked` の warning(像の対象が分かればそれも)を出して、ボードとは照合しない。
- **ボードの側は、像がどのチップ向けかを確かめない。** 別のチップ向けの像も受け取られて起動しなくなり、戻すには debug probe か工場の bootloader が要る。断るのは ch32rv なので、ほかの道具(`espota.py` など)で送る像は守れない。
- UDP 方式の送り方: DATA を 3 個先まで送り、欠けたら(後の個への返事が前の offset のまま、または待っても無応答)そこから送り直す。待つ時間は、その転送で測った「1 個に掛かる時間」(最近の長いもの。少しずつ下げる)× 送ってある個数 × 2、1 個は短くても 75 ms とみなす(まだ測っていない間は 1 秒待つ)。1 個の時間はボードのフラッシュで決まり(CH32V307 で約 75〜100 ms。最初の数個だけ約 5 ms)、3 個先まで送っている間は、欠けていなくても答えが最大 319 ms 途切れる。以前の固定の 150 ms では、欠けていないのに 93 個中 9〜10 個を送り直していた。ボードが HELLO で受けられる個数を言えば、3 個でなくその個数(8 まで)。欠けた後は 1 個ずつに落とし、4 個通ったら 2 個に戻し、その転送の間は 3 個にしない(受信バッファの少ない CH32V208 / V203RB は 3 個だと時々あふれ、2 個ならあふれず、所要時間は同じ。1 個ずつに落とすのは、フラッシュの遅いボードの受信の待ち行列を、送り直しで埋め続けないため。CH32V307 で 45 KB に 135 秒かかったことがある)。DATA に 8 秒答えが無ければ exit 40(`transport-timeout`)。送り直した数は `resent`。最後の END の返事だけが来ないときは、入れ替わったかもしれないことを伝えて exit 40。
- **走っているスケッチの照合**(UDP 方式。HELLO の返事の追加項目。返事は届いた長さだけ読むので、追加の無い古いコアのボードは今までどおり): `start`(像の中でスケッチが始まる位置 = ローダーの大きさ)、`limit`(スケッチ 1 本の上限)、`len` と `crc`(走っているスケッチの長さと CRC-32/MPEG-2)、`state`、`rollback`、`window`。
  - 送る前: 像がローダーの大きさ以下、またはスケッチが `limit` を超えれば exit 24。長さと CRC が像のスケッチと一致すれば何も送らない(`skipped: true`、`scope: "none"`。再起動もしない。パスワードも要らない)。
  - 送った後: 再起動を待って HELLO をもう一度聞く(最長 60 秒。実測: 新しいスケッチが答えるまで CH32V407 で 7 秒、V307 / V203RB で 10〜19 秒、起動しないスケッチから前のものに戻るまで最大約 26 秒)。一致すれば `running: true` と `state` / `can_rollback`。違うスケッチが走っていれば(起動しなかった、ローダーが前のものに戻した)exit 50(`not-running-after-write`)。END から 2 秒の間は、再起動前の元のスケッチの答えかもしれないので採らない。答えが無い、または何を走らせているか言わない(古いコアのスケッチを書いた)ときは成功のまま `running: null`。
- espota: PC の TCP の口は空いたもの。firewall のために決めたいときは `--host-port`。古い MD5 の認証(arduino-esp32 3.3.1 より前、arduino-pico)は話さない(exit 24)。
- 失敗の exit code: 応答なし 10、パスワード 15、像の照合 30、フラッシュ・転送 40、書けたが新しいスケッチが走っていない 50。失敗したボードは元のスケッチのまま動き続ける。
- `flash --probe ch32rv-ota://…` / `espota://…` も同じに書く(IDE は選ばれた port をそのまま渡すため)。パスワードは環境変数だけ。
- `ota list` は HELLO を全 IPv4 の口からブロードキャストし(サブネットのブロードキャストと 255.255.255.255)、答えたボードを出す。espota のボードは答えない。

## 5. 呼び出し例

Arduino recipe(platform.txt、ArduinoCore-CH32RV の upload)。port は discovery の address をそのまま渡し、ch32rv が自分で解く。debug probe の経路(`wchlink://` / `oep://` / serial port)は `--probe`、書き込み先の経路(`ch32rv-app://` / `ch32rv-isp://` / `ch32rv-hid://`)は `isp` / `boot` の `--device`。`{build.ch32rv_chip}` は板ごとに SKU か family、ch32rv に名前の無い series の板は series 名(DB に無ければ exit 20 で書く前に止まる)。`auto` は使わない(つながっている別の chip に書いてしまう。docs/freeze-decisions.ja.md §1):

```text
"{path}/{cmd}" flash "{build.path}/{build.project_name}.elf" --format elf --chip {build.ch32rv_chip} --reset run --confirm-run --non-interactive --progress none {upload.verbose} --probe "{upload.port.address}"
"{path}/{cmd}" --non-interactive --progress none isp flash "{build.path}/{build.project_name}.elf" --chip {build.ch32rv_chip} --entry auto --device "{upload.port.address}" {upload.verbose}
"{path}/{cmd}" --non-interactive --progress none boot dfu flash "{build.path}/{build.project_name}.bin" --format bin --device "{upload.port.address}" {upload.verbose}
"{path}/{cmd}" --non-interactive --progress none boot hid flash "{build.path}/{build.project_name}.elf" --device "{upload.port.address}" {upload.verbose}
"{path}/{cmd}" --non-interactive --progress none ota flash "{build.path}/{build.project_name}.elf" --chip {build.ch32rv_chip} --device "{upload.port.address}" "--password={upload.field.password}" {upload.verbose}
```

- 像は ELF を渡す(像の対象のほか、RAM の大きさと STORE も分かる。§3.1)。
- パスワードは `"--password={upload.field.password}"` と 1 つの引数にする。`--password "{…}"` と分けると、欄が空のとき arduino-cli(1.5.1 で確認)が空の引数を落とし、値の無い `--password` になって exit 2。

CI / HIL:

```sh
ch32rv probe firmware check --min 2.12 --probe name:bench-01        # 既知不良版なら exit 12
ch32rv flash app.elf --probe name:bench-01 --json > result.json     # 結果を JSON で残す
ch32rv run tests.elf --probe name:bench-01 --source dmdata --exit-on semihosting
```

日常:

```sh
ch32rv flash blink.elf --monitor sdi      # 書いて、走行確認して、そのまま SDI print を見る
ch32rv doctor                             # 動かない時の一手目
```

## 6. 互換性ポリシー

- **互換は約束しない**(2026-12-22、ユーザーの判断)。どの版でも、1.0.0 の後でも、互換を崩す更新はありうる。頼る側は版を固定する。
- 変わったことの知らせ方:
  - 変わった所は CHANGELOG に書く。
  - **contract 版**(JSON schema・NDJSON event・exit code)は CLI 版と独立に管理し、破壊的変更のときに上げる。field の追加では上げない。
  - `--json` の schema は `docs/contract/` に置く。schema は知らない field を禁じない。実際の出力は試験(cli/tests/contract.rs、ほかの試験の `--json` も)で schema と照合する。

## 7. 参照

- [requirements.ja.md](requirements.ja.md)(吸収マップと根拠)
- `../../ArduinoCore-CH32RV/platform.txt`(recipe 制約の現物)
- [Arduino Pluggable Discovery / Monitor specification](https://arduino.github.io/arduino-cli/latest/pluggable-discovery-specification/)

### H417 のコア選択

`ch32rv --probe serial:49808F06CE30 --core 1 dbg reg read csr:0xf14` は core 1 の mhartid を読む。`dbg regs` / `dbg halt` / `dbg resume` / `dbg step` / `dbg reg` / `dbg dmi` と `read` は、同じ attach セッションで選択した hart を扱う。DMCONTROL の halt / resume / reset-ack 書き込みでも選択を保持する。`--core 0` は通常の経路を使う。

core 1 の `read` は、LinkE の bulk read による暗黙のコア切替を避けるため DMI 経由で行う。RAM は `--range` で実アドレスを指定する(H417 の RAM bank を `--region ram` では指せない)。`gdb` は §4.6。Flash・option byte の変更、システム reset、monitor などは core 1 に対応しない(exit 24)。raw `dbg dmi write` は expert 操作で、DMCONTROL の直接変更も transport が保持する hartsel に反映する。

WCH-Link の AttachChip / DetachChip は probe firmware 自身の操作を含む。`--core 1` はその副作用や他コアの状態を完全に隔離する保証ではない。選択していないコアを halt / resume しないことを USB 上の host 発行 DMCONTROL で検証する。

選ばなかったコアの扱い: LinkE の AttachChip は、選ばなかった hart も止め、DetachChip では放さない。そのままでは `--core 0 read` の後に core 1(V5F)が、`--core 1 dbg resume` の後に core 0(V3F)が止まったまま残る。

- `dbg` 以外のコマンド(`read`、`flash`、`reset`、`target info` など)は、接続した直後に各 hart を調べ、終わるときに「接続する前に走っていた hart」だけを resume する。走っていたとみなすのは、走っている hart と、pc が 0 でない所で止まっている hart(AttachChip に止められたもの)。DMSTATUS の `allhavereset` は判定に使わない(reset の後に core 0 の WAKEIP で起きた core 1 は、立てたまま走る。resume のときに ack する)。終わるときにも同じ条件をもう一度確かめる。core 0 を選んだときの core 0 は LinkE に任せる(`flash --reset none` などはそのまま止めておく)。**reset から止まっている hart は resume しない**: H417 の core 1 は reset の後 pc 0(V3F の image)で止まっていて、resume すると両コアが core 0 のスケッチを走らせた(7b42aff の `--release-dm reset` で ArduinoCore-CH32RV が実測)。そのため、別の session の `dbg halt` で止めた hart も、`dbg` 以外のコマンドの後には走り出す。
- `dbg` のコマンドは、選ばなかったコアに触らない(上の約束どおり)。両方を走らせるには `dbg resume --all` を使う。選んだ hart を resume し、終わるときに他方も resume する。
- デバッガの状態を残さずに試すには `--release-dm`(§2 の表)を使う。

OEP の probe 越しの `--core 1`: probe の高水準の op は hart 0 のものだけなので、core 1 は生の DMI の Debug Module で扱う(hartsel = 1)。core 0 は止めずに attach する。probe が core 0 を止めて退避している間に生の DMI を書くと、probe は退避した s0 / s1 / a0 / a1 を捨てるため。abstract command が上書きする DATA0 / DATA1(走っている program の dmseq / DMDATA の console の枠)は、終わるときに戻す(`dbg dmi` は書いたものが利用者のものなので戻さない)。hart の状態は WCH-Link と同じく、`dbg` のコマンドが残したまま(`dbg regs` も止めたまま残す。`dbg resume` で走らせる)。`read` は、走っていた core 1 を読む間だけ止めて走らせる。target が CH32H417 でなければ exit 24。実機確認: ESP32-P4X の probe(0.0.56)の先で V5F の sketch が走る CH32H417 で、`--core 1 dbg halt` / `regs`(mhartid = 1)/ `resume`(次の `regs` で pc が進んでいる)と `--core 1 read` が通り、その後も core 0 の `dbg halt` / `resume` は普段どおりで、core 1 は走っていた(DMSTATUS allrunning)。
