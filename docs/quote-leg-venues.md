# Quote型・特殊leg venue 設計メモ（2026-12-23）

出来高順に並べ、中堅以上のarb botが来ない領域（小規模dApp・long-tail・
特殊leg型）までカバー範囲を広げるための設計メモ。実装済みvenueは
`src/constants.rs` の DexEntry を正とし、ここには未実装の特殊型だけを残す。

前提（ユーザー指示）: flash loan は lending protocol 経由でなく
**DEX flash swap** でよい。DEX flash swap が使えない venue は
自己資金（prefunded）前提と明記する。lending flash の実装は必須にしない。

## 1. Metric propAMM（6チェーン、約$274M/日）

- 仕組み: Price Provider が bid/ask/reference を publish し、bin
  （reference からの乖離%帯）内の流動性に fill する oracle-guided pool。
  quote は spread・bin fee・notional fee 込みの「full price」。
- quote取得: (a) 公開API（Ethereum/BSC/Robinhood、pool status が
  `healthy` のものだけ quotable）、(b) on-chain: pool 直接 call は
  partial fill でも成功しうる（戻り値 amount の確認必須）、
  SimpleRouter 経由が推奨。Ethereum には IPropAMM 標準 interface
  `quote(tokenIn, tokenOut, amountIn) view` /
  `swap(tokenIn, tokenOut, amountIn, amountOutMin, recipient, deadline)`
  （push-payment: 先に tokenIn を venue へ送る）の adapter があり、
  LambdaClass PropAMMRouter が Metric を含む複数 propAMM を比較する。
- atomic実行: 可。ただし価格は maker の price update が同一ブロックの
  直前に builder 経由で入る前提（update-dependent pool）。通常の
  mempool 送信では quote 時点の価格が執行時に保証されず、staleness
  チェック（anchored pool は最大15秒）で revert しうる。arb leg としては
  「quote は参考、執行は minOut で守る」設計が必須。
- 必要なleg型: 新規 `QuoteLeg`（pool state を持たず、eth_call quote +
  swap calldata 生成のみ。cycle-finding 用の marginal price は quote の
  2点差分で近似し、depth は quote ladder で測る）。
- flash: DEX flash swap 不可（pool は flash callback を提供しない）。
  自己資金前提。ただし他venueの flash swap で調達した資金をこのlegに
  通す複合cycleは可。
- 工数感: QuoteLeg 基盤（discovery=API/registry、quote ladder、
  executor sentinel）で中規模。価格鮮度の問題で単独では歪みが残りにくく、
  優先度は「他venueとの価格差検知」用途から。

## 2. Ekubo（約$28M/日、EVM V3）

- 仕組み: Core singleton + lock/callback（UniV4 型に近いが独自）。
  pool type は concentrated / stableswap / full-range / TWAMM /
  MEV-capture 等が同一 Core 内に共存。
- quote取得: Quoter API（block-pinned split route）か、Yul Router の
  `quote(bytes routeData)`（lock 内で実行して revert で結果を返す、
  残高・承認不要）。route bytes は packed 独自形式で SDK
  （`@ekubo/yul-router-sdk`）が生成する。Rust 側で route encoder を
  自前実装する必要がある。
- atomic実行: 可。Yul Router direct mode（calldata そのものが route）
  は input pull + recipient 支払いまで settle する。executor からは
  「router へ packed bytes を投げる」汎用 call leg で足りる。
- 必要なleg型: QuoteLeg（discovery は Quoter API か event index。
  pool state の自前保持は pool type ごとに math が要るため、
  まずは quote-only で cycle 候補に入れる）。
- flash: Core lock 内で delta を相殺できるため、lock を持つ側
  （executor が locker になる実装）なら実質 flash 的な無担保執行が
  可能。Yul Router 経由の単純 leg では自己資金前提。
- 工数感: route encoder の Rust 移植が主コスト。中〜大。

## 3. Kuru / Hanji CLOB（Monad 計約$10.6M/日）

- Kuru: on-chain FIFO orderbook。taker 用に exact-input `swap`
  （minAmountOut 保護、partial fill の used/received を返す）と
  view の `estimateSwap` / `SpotPeriphery.estimateSwap(s)` がある。
  native MON は address(0) 表現。maker 側は margin account 前提だが
  taker leg は通常の swap と同じ形。
- Hanji: on-chain orderbook（Base/Monad/Etherlink）。taker fee 0.01%
  程度、book の level を食う形の price impact。
- quote取得: Kuru は estimateSwap の eth_call。Hanji は book state
  （best bid/ask + depth）の読み取りか aggregator quote。どちらも
  「板の snapshot がそのまま執行価格」ではない点は AMM と同じで、
  minOut で守る。
- atomic実行: 可（taker swap は単一 tx）。ただし板は他 taker と競合し、
  執行までに level が消えうる。
- 必要なleg型: QuoteLeg（discovery = market registry / 既知 market
  一覧、marginal price = best bid/ask、depth = estimateSwap ladder）。
- flash: CLOB 自体に flash swap なし。自己資金前提（他venue flash
  との複合は可）。
- 工数感: Kuru は estimateSwap がある分小〜中。Hanji は book 読み取り
  ABI の特定から。中堅botが来ない理由は Monad の薄さと CLOB 専用
  実装コスト。

## 4. Valantis（HyperEVM、sovereign pool / STEX）

- 仕組み: pool ごとに pricing curve・fee logic・oracle が異なる
  sovereign pool。HOT 型は off-chain QuoteSigner の署名 quote で
  swap する（価格・volume の on-chain bounds 内）。
- quote取得: pool 型依存。STEX は router/aggregator 経由、HOT は
  署名 quote の取得（RFQ 的）が前提で、permissionless な eth_call
  quote が常にあるとは限らない。
- atomic実行: 署名 quote が手元にあれば可。quote 取得が off-chain
  依存のため、cycle 検知の常駐ループには乗せにくい。
- 必要なleg型: QuoteLeg + 署名 quote の保持・期限管理。
- flash: 不可。自己資金前提。
- 工数感: pool 型の棚卸しから。大。stHYPE 等 LST pool の
  mint/redeem（linear leg）側の方が先に価値が出る可能性。

## 5. Balancer V3

- 現状: 部分実装済み。discovery は Balancer API 経由で V3 STABLE
  pool を取得し（`src/discovery/balancer.rs`、on-chain V3 discovery
  は対象外と明記）、quote は V3 Router、executor は sentinel 13 で
  `swapSingleTokenExactIn` を実行する。weighted 等 STABLE 以外の
  pool type と on-chain 列挙（Vault の pool registry event）が残件。
- flash: Balancer V3 Vault は flash loan を提供するが、本方針では
  DEX flash swap 優先のため必須にしない。自己資金 or 他venue flash
  との複合で足りる。
- 工数感: pool type 拡張は小、on-chain discovery は中。

## 6. LFJ Liquidity Book quoter

- 現状: 実装済み。LB V2.1/V2.2 は factory 列挙 + pair `getSwapOut`
  の exact quote、LBQuoter は carried（`src/constants.rs` LFJ_LB_*）。
  残件は quoter の公式 listing 未確認 chain（例: 一部 chain で LB を
  quoter 無しで止めている箇所）の確認と、DLMM 系 fork
  （Pharaoh DLMM 等）への横展開可否。Pharaoh には DLMMFactory /
  DLMMRouter / DLMMQuoter が公式 docs にあり、LB leg に乗るかは
  未検証（今回の Pharaoh 対応は V3 + legacy V2 のみ）。
- flash: LB pair の flash loan 機能はあるが必須にしない。

## 7. Algebra（非標準 CL）

- 現状: 未モデル（HyperEVM の KittenSwap 等が Algebra で
  「NOT modelled, no leg type」と constants に明記）。
- Algebra は UniV3 fork だが fee が dynamic で、pool の `fee()` /
  tickSpacing の扱いと quoter ABI が fork ごとに違う。Ramses 型
  （tickSpacing-keyed quoter + dynamic fee refresh）に近いものは
  既存 leg に乗る可能性があるが、venue ごとに quoter の実測が要る。
- 工数感: 乗れば DexEntry 追加のみ（小）、乗らなければ
  QuoteLeg 化（中）。

## まとめ: QuoteLeg 基盤が共通の前提

Metric / Ekubo / CLOB / Valantis はいずれも「pool state を自前で
保持せず、eth_call quote（ladder）+ swap calldata」で扱う QuoteLeg
が共通部品になる。cycle-finding には marginal price（小額 quote の
単価）と depth（ladder の劣化）だけを渡し、執行は minOut 付き
calldata で守る。flash は DEX flash swap のある venue 側で調達し、
QuoteLeg 単独では自己資金前提と明記する。
