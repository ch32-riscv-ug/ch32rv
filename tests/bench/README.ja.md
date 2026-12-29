# 実機ベンチ試験(Linux / Windows / macOS 共通)

ch32rv の書き込み・reset・GDB・ブローカーを、つないである全部の板で同じ順に試し、合否と所要時間を表に残す。リリースの前は、3 つの OS でこれを流す。必要なのは Python 3.11 以上と GDB だけで、package は要らない。

```sh
cargo build --release --locked -p ch32rv
python3 tests/bench/bench.py --tool target/release/ch32rv
```

Windows では `python tests\bench\bench.py --tool target\release\ch32rv.exe`。別々の probe の板は同時に進む。1 つでも失敗すれば終了コード 1。

| 引数 | 意味 |
|---|---|
| `--board <name>` / `--case <case>` | その板・ケースだけ(繰り返せる) |
| `--list` | 何を流すかを表示するだけ。何も開かない |
| `--bench <file>` | 板の一覧(既定 `tests/bench/bench.local.toml`) |
| `--out <dir>` | 結果の場所(既定 `tests/bench/results/<日時>/`) |

## 板の一覧(`bench.local.toml`、git には入れない)

**ここに書いた板だけに書き込む。** 最初に石を調べ、`expect` と違えば何も書かずにその板を失敗にする。flash の中身は試験用のプログラムに置き換わり、元には戻さない。オプションバイト、読み出し保護、BOOT 領域の中身は変えない。

```toml
gdb = "/path/to/riscv32-unknown-elf-gdb"   # ArduinoCore-CH32RV の ch32rv-toolchain に入っている
discovery = 10                             # `arduino discovery` を繰り返す回数

[[board]]
name = "v307"
address = "wchlink://0123456789AB"         # ch32rv probe list / arduino discovery の表示のまま
expect = "CH32V307"                        # 型番か family の先頭
skip = { not-running = "理由" }            # 流さないケースと、その理由(任意)
core1_elf = "/path/to/v5f-sketch.elf"      # CH32H417 だけ。core 1 で loop() が動くスケッチ(任意)
```

`[core]` の表は ArduinoCore-CH32RV の試験用で、ここでは読まない。

## ケース

| ケース | 確かめること |
|---|---|
| `discovery` | `arduino discovery` を繰り返しても落ちず、一覧の板が毎回全部出る |
| `flash` | 中身の違う 2 つの image を順に書き、別に読み戻して一致。違う image の `verify` は exit 30。書いた後に走る |
| `flash-again` | 続けて 4 回書ける |
| `reset` | `reset --confirm-run` の後に走っている |
| `not-running` | 最初の命令で落ち続けるプログラムを「走っていない」と判定する(exit 50)。直前の GDB のブローカーが残っていても同じ。そこで stepi しても GDB の session が切れない |
| `gdb` | ブレークポイントで 2 周続けて止まり、1 命令進み、切り離した後も走る |
| `gdb-other-address` | flash の同じ page に、2 通りの番地(0x18 と 0x08000018)でブレークポイントを置いても、continue が毎回戻り、外した後の flash が元どおり |
| `gdb-watch` | RAM の変数を `watch` / `rwatch` / `awatch` で見張り、書き込みのたびに止まる(1 バイトだけの書き込み、2 つ同時も)。止まれない石(V407・H417 以外)では GDB が断り、session は続く |
| `gdb-load` | `load` と `monitor reset halt` の後、最初の 1 周目で止まる |
| `bad-address` | 無い番地を見たり書いたりしても a0・mcause・mtval が変わらない。CH32V103 は、どの番地を読んでも例外にならないので流さない |
| `gdb-late` | サーバーの返事が 6 秒遅れても GDB がつながる |
| `gdb-busy` | ほかの GDB が使用中の板に GDB をつなぐと、断る理由が GDB の画面に出る |
| `killed-debugger` | ブレークポイントを置いたまま GDB・サーバー・ブローカーを強制終了した後、reset / flash / 次の GDB のどれでも元どおり走り、待たされない。ハードウェアトリガの無い石では flash と次の GDB(ブレークポイントが flash に書かれていて、reset では消えない) |
| `killed-broker` | ブローカーだけを強制終了した後、次の GDB が 3 秒以内に始まる |
| `core1` | CH32H417 の core 1 で、スケッチのブレークポイントに 2 回止まる。`core1_watch` に変数の名前があれば、その変数への書き込みでも 2 回止まる |
| `boot-area` | CH32H417 の BOOT 領域に同じ中身を渡すと何も書かず、違う中身は断る(exit 24) |

失敗したケースの後は、試験用のプログラムを書き直してから次へ進む(表の `recover-…`)。

書く image は、`not-running` のものを除き、どれも先頭に走るプログラムがある。CH32H417 は最初の命令で落ちる image を書くと reset を繰り返し、次の書き込みを断る(exit 21)。戻すには `ch32rv recover --method unbrick`。そのため H417 では `not-running` を `skip` に入れる。

## 結果

`summary.md`(表と、失敗・省略の理由)、`result.json`(同じ内容。ch32rv の版と SHA-256、OS を含む)、`<板>/<ケース>.log`(実行したコマンドと出力の全部)。失敗を報告するときは、この場所をまるごと渡す。

## 試験用のプログラム

`bench.S` は RAM も周辺も使わない周回プログラムで、1 つの `bench.bin` がどの CH32(RISC-V)でも走る。作り直すときは `build.sh <clang のある場所>`。GDB はレジスタの本数が石と違う ELF を受け付けないので、ELF は 16 本用(CH32V00x)と 32 本用の 2 つがある。
