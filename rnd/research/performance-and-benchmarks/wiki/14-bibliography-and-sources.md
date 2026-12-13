# 14 — Verified Primary Bibliography, Carry-Forward Resources & Baseline Consolidation Index

> **Navigation:** [← Wiki Index](./index.md) · [← 13 Operational Glossary](./13-glossary.md) · [09 OSS Tools Catalog](./09-oss-tools-catalog.md) · [12 Verification Ledger](./12-verification-ledger-and-cross-model-protocol.md) · **Validation:** Cross-Model Arbitrated (Gemini 4 Neon XHigh × GPT-6.2-Astra XHigh, `2026-12-09`)

> [!NOTE]
> **Quick Navigation & Scope:** Single authoritative bibliographic archive for this `26`-page Engineering Wiki — containing all **`228` peer-reviewed papers & standards** (`225` unique verified DOIs, `71` verified arXiv IDs, `0` broken/volume-as-paper DOIs), all **`21` Python PEPs**, all **`17` public + `6` local engineering handbooks**, all **`258` non-overlapping carry-forward official documentation/crate/skill/MCP URLs** (complementing the `295` deduplicated OSS tools + `17` archived / `3` EOL Quarantine Wall in [`09-oss-tools-catalog.md`](./09-oss-tools-catalog.md)), the **`2026-12-04 v2` → `2026-12-09` Consolidation Changelog**, and all **`197` preserved Goodfetch baseline repository paths** (`HEAD 2e1d14659f` drift notes).
>
> **Sections:** [1. Consolidation Changelog & Corpus Tally](#1-consolidation-changelog--corpus-tally-2026-12-04-v2--2026-12-09) · [2. Academic Papers & Standards (`228`)](#2-academic-papers--standards-228-unique-entries--225-verified-dois--71-verified-arxiv-ids--0-broken-dois) · [3. Verified Python PEPs (`21`)](#3-verified-python-peps-21-peps-sorted-numerically) · [4. Public & Local Engineering Wikis](#4-canonical-public-engineering-wikis-books--vendor-manuals-17-public--6-local-sources) · [5. Carry-Forward Official Docs, Crates & Ecosystem Sources (`258`)](#5-carry-forward-official-documentation-crates--ecosystem-sources) · [6. Preserved Goodfetch Baseline Repository Paths (`197`)](#6-preserved-goodfetch-baseline-repository-paths-index-197-verified-2026-12-04-paths--2026-12-09-delta-notes)

---

## 1. Consolidation Changelog & Corpus Tally (`2026-12-04 v2` → `2026-12-09`)

- **Scope Expansion & Cross-Model Fusion (Zero Regression on `2026-12-04`):** Expanded from Goodfetch + CPU/OS/Stats/Rust/TS/Python into full universal coverage across GPU/NPU/TPU/Apple Metal/WebGPU/Cortex-M, Containers/K8s/Cloud/Windows/macOS/Mobile OS kernels, PQC TLS 1.3 (`RFC 10024`) & QUIC (`RFC 9000 §8.1`), `20+` language/execution models (`Rust 1.100.1`, `C23`/`C++26`, `Zig 0.17.1`, `Swift 6.4.3`, `Wasm 3.0`/`WASI 0.3`, `OpenJDK 27.0.1.1`, `.NET 11.0.1`, `Go 1.27.5`, `BEAM OTP-29.2`, `Node 24.24.0`/`26.15.0`, `TypeScript 7.0.2 bin.tsc`, `Bun 1.4.5`, `Deno 2.9.9`, `workerd`, `CPython 3.11–3.16`, `Ruby 4.0–4.1`, `PHP 8.4–8.5`, `LuaJIT`, plus `Julia`/`R`/`Fortran`/`Haskell`/`OCaml`/`Dart`), all frontend/mobile/desktop/game/audio/backend/DB/search/AI/LLM/RAG/multimodal/edge-ML frameworks (with `15`-driver load-gen clock contracts and `13` framework probes), Sustainability (`METRION`, `SCI`, `SWDM v4`), FinOps (`$/goodput`, `FOCUS 1.3/1.4`), Production OTel 4-signal observability, `9` E2E blueprint designs (`BP-01`–`BP-09`), `28` industrial case studies (`+4` Run B supplements), and `17` public + `6` local engineering wikis.
- **Encyclopedic Growth (Programmatically Verified `0%` Duplicates):** Core glossary grew `426 → 524` (Run A) → **`572`** (`+48` net-new verified Run B/`X1`–`X3` concepts; `+10` governance preserved = **`582` terms**, `0` duplicates); disambiguations grew `12 → 42 → 45` (`+3` cross-model); papers/standards grew `160` (`159` unique) → `205` → **`228`** (**`225` unique verified DOIs, `71` unique arXiv IDs, `0` broken DOIs, `0` French leaks**); active OSS tools expanded `157 → 264 → 278` (**`+17` archived repos / `16` tool families quarantined + `3` unarchived-retired/EOL warnings + `21` forensic mixed-license/unresolved-grant ledger entries + `258` non-overlapping carry-forward resources = `556` unique OSS/resource entries**); Goodfetch live repo delta (`2026-12-04 → 2026-12-09`, `+566` commits) recorded across all `197` preserved paths (`4` historical paths absent at `HEAD` flagged).

### Corpus Growth & Uniqueness Proof (`0%` Duplicates)

(`2026-12-04 v2` → `2026-12-09` Final)

| Corpus Asset | `2026-12-04 v2` Baseline | Run A Draft | `2026-12-09` Final Consolidated | Net Cross-Model Reconciliation & Uniqueness Proof |
| :--- | ---: | ---: | ---: | :--- |
| **Core A → Z Operational Glossary Terms (§2.1)** | `426` | `524` | **`572`** | `426` baseline + `98` Run A + `48` net-new verified Run B/`X1`–`X3` concepts · **`0` duplicates** |
| **Goodfetch Governance Terms (§2.2)** | `10` | `10` | **`10`** | All `10/10` preserved verbatim outside core count · **`0` collisions** |
| **Consolidated Disambiguations (§3)** | `12` | `42` | **`45`** | `12` baseline (`D01`–`D12`) + `30` universal (`D13`–`D42`, all `X1`–`X3` patched) + `3` cross-model (`D43`–`D45`) |
| **Academic Papers & Standards (§4.1)** | `160` *(159 uniq)* | `205` | **`228`** | `184` canonical/V2 + `21` standalone baseline (`v2-#38` DOI & English fixed) + `23` net-new Run B/`X1`–`X3` & restored DOIs · **`225` unique DOIs, `71` unique arXiv IDs, `0` broken DOIs** |
| **Verified Python PEPs (§4.2)** | `21` | `21` | **`21`** | `21/21` PEPs preserved (`PEP 744` frozen `2026-06-05`, `PEP 836` withdrawn `2026-10-19`, `v3.16.0a2`/`main` `Python/jit.c` status noted) |
| **Public & Local Engineering Wikis (§4.3)** | — | `17 + 5` | **`17` public + `6` local** | `17` canonical public handbooks + `5` local wiki clusters + consolidated `rnd/research/performance-and-benchmarks/wiki/` & Run B `rnd/lab/reports/` harvest |
| **Active OSS Tools & Harnesses Directory ([`09-oss-tools-catalog.md`](./09-oss-tools-catalog.md))** | `147 + 10` | `264` | **`278`** | `256` Run A canonical + `8` `V2 §6` + `14` verified Run B tools (`Intel GPA` removed to EOL; all `X1`–`X3` version/license/redirect/matrix patches applied) |
| **Archived Quarantine + Retired/EOL Wall ([`09-oss-tools-catalog.md`](./09-oss-tools-catalog.md))** | `5` flagged | `10` archived | **`17` archived (`16` tool families) + `3` retired/EOL** | Expands Quarantine Wall from `10` → `17` individual archived GitHub repos (`16` tool families) + `3` unarchived-retired/vendor-EOL warnings (`0` in active/carry-forward tables) |
| **Forensic Mixed-License & Unresolved-Grant Ledger ([`09-oss-tools-catalog.md`](./09-oss-tools-catalog.md))** | — | — | **`21` entries** | All `21` file-level mixed-license, component-grant, `6` unresolved-grant (`ctgrind`, `rel_bench`, `RTLF`, `SILENT`, `wperf`, `FBDetect`), and release-channel traps (`X3 §3.3`) |
| **Baseline Carry-Forward Resources (§4.4.3)** | `402` total §6.3 | `265` | **`258`** | Non-overlapping baseline docs, skills, MCPs, and micro-utilities (`0` URL collisions with [`09-oss-tools-catalog.md`](./09-oss-tools-catalog.md); combined unique OSS/resource entries = **`556`**) |
| **Goodfetch Baseline Repository Paths (§4.5)** | `197` | `197` | **`197`** | `197/197` `2026-12-04 §6.4` paths preserved with `2026-12-09` live repo drift notes (`HEAD 2e1d14659f`) + `4` historical paths absent at `HEAD` flagged |

---

## 2. Academic Papers & Standards(`228` Unique Entries · `225` Verified DOIs · `71` Verified arXiv IDs · `0` Broken DOIs)

*Every DOI and arXiv ID below was verified against Crossref (`type`/`title`/`author` metadata — banning empty-title Handle API `200` rubber-stamping per `X2-D38`), DataCite (`10.5441/002/edbt.2016.42`), or arXiv. Binding bibliographic fixes applied: `W3-P22` (`X2-D01`) replaces the ICPE '26 proceedings-volume DOI with the actual peer-reviewed ICPE 2026 EVT latency paper **Orangel Azuaje & Ana Aguiar (2026), `10.1145/3777884.3797817`**; `W1-P15` (`X1-D17`) adds Springer LNCS `10.1007/978-3-032-38692-2_1` for `SILENT`; `W3-P06` adds SoCC 2026 `10.1145/3828161.3857900` for *Load Fiction*; `v2-#38` (`X3-29`) corrects the single-`F` FOCS '99 DOI typo to **`10.1109/SFFCS.1999.814600`** and translates leaked French text to English; and `§4.1.3` fuses `23` net-new Run B/`X1`–`X3` verified papers and restored `2026-12-04` DOIs (including fixed PREDATOR `10.1145/2555243.2555244`).*

#### 4.1.1 Canonical Run A Paper & Standard Cards + `V2 §6` Standards (`184` Entries, Arbitrated)

| Canonical ID | Authors / Body | Year | Title | Venue / Standard | Verified DOI / arXiv / Official URL |
| :--- | :--- | :-: | :--- | :--- | :--- |
| `W1-P01` | Ahmad Yasin | `2014` | Top-Down Microarchitecture Analysis Method (`TMAM`) | IEEE International Symposium on Performance Analysis of Systems and Software (ISPASS 2014) | `https://doi.org/10.1109/ISPASS.2014.6844459` |
| `W1-P02` | Samuel Williams, Andrew Waterman & David Patterson (2009); Aleksandar Ilic, Frederico Pratas & Leonel Sousa (2014) | `2009 / 2014` | Roofline & Cache-Aware Roofline Model (`CARM`) | Communications of the ACM 52(4) (2009); IEEE Computer Architecture Letters 13(1) (2014) | `https://doi.org/10.1145/1498765.1498785` · `https://doi.org/10.1109/L-CA.2013.6` |
| `W1-P03` | Charlene Yang, Yunsong Wang, Steven Farrell, Thorsten Kurth & Samuel Williams | `2020` | Hierarchical Roofline Analysis for GPUs & Deep Learning | Concurrency and Computation: Practice and Experience (CPE 2020) & arXiv (`2009.05257`) | `https://doi.org/10.1002/cpe.5547` · `https://doi.org/10.48550/arXiv.2009.05257` |
| `W1-P04` | Weile Luo, Ruibo Fan, Zeyu Li, Dayou Du, Hongyuan Liu, Qiang Wang & Xiaowen Chu | `2024` | Benchmarking and Dissecting the Nvidia Hopper GPU Architecture | IEEE International Parallel and Distributed Processing Symposium (IPDPS 2024), pp. 656–667 | `https://doi.org/10.1109/IPDPS57955.2024.00064` |
| `W1-P05` | Norman P. Jouppi et al. (Google) | `2017 / 2023` | Google TPU (`ISCA 2017`) & TPU v4 Optically Reconfigurable Supercomputer (`ISCA 2023`) | ACM/IEEE ISCA 2017 & ISCA 2023 | `https://doi.org/10.1145/3079856.3080246` · `https://doi.org/10.1145/3579371.3589350` |
| `W1-P06` | Ao Li, Marion Sudvarg, Zihan Li, Sanjoy Baruah, Chris Gill & Ning Zhang | `2025` | `Tintin`: Uncovering and Managing Hardware PMU Multiplexing Uncertainty | 19th USENIX Symposium on Operating Systems Design and Implementation (OSDI 2025) | `https://www.usenix.org/conference/osdi25/presentation/li` |
| `W1-P07` | Vincent M. Weaver, Dan Terpstra & Shirley Moore (2013); AMD Revision Guide `58251` Rev 1.10 (2025) | `2013 / 2025` | PMU Non-Determinism, `instructions:u` Overcounting & AMD Zen 5 Turin Errata | IEEE ISPASS 2013; AMD Family 1Ah Models 00h–0Fh (EPYC 9005 Turin) Revision Guide (`58251`, March 2025) | `https://doi.org/10.1109/ISPASS.2013.6557172` |
| `W1-P08` *(aliases: `W3-P10`)* | Todd Mytkowicz, Amer Diwan, Matthias Hauswirth & Peter F. Sweeney (2009); Charlie Curtsinger & Emery D. Berger (2013) | `2009 / 2013` | Binary Layout Measurement Bias & `STABILIZER` | ACM ASPLOS 2009 & ACM ASPLOS 2013 | `https://doi.org/10.1145/1508244.1508275` · `https://doi.org/10.1145/2451116.2451141` |
| `W1-P09` *(aliases: `W4-P02`)* | Maxim Panchenko, Rafael Auler, Bill Nell & Guilherme Ottoni (2019); Han Shen et al. (2023); Meta FDO Authors (2024) | `2019 / 2023 / 2024` | Post-Link Binary Optimization (`BOLT`, `Propeller`) & `Stale Profile Matching` | IEEE/ACM CGO 2019 (`BOLT`); ACM ASPLOS 2023 (`Propeller`); ACM CC 2024 (`Stale Profile Matching`) | `https://doi.org/10.1109/CGO.2019.8661201` · `https://doi.org/10.1145/3575693.3575727` · `https://doi.org/10.1145/3640537.3641573` |
| `W1-P10` | Andreas Abel & Jan Reineke (2019, 2020, 2022); Yishen Chen, Ajay Brahmakshatriya, Charith Mendis et al. (2019) | `2019–2022` | Measured Instruction Models & Static Throughput Analyzers (`uops.info`, `nanoBench`, `uiCA`, `BHive`) | ACM ASPLOS 2019; IEEE ISPASS 2020; ACM ICS 2022; IEEE IISWC 2019 | `https://doi.org/10.1145/3297858.3304062` · `https://doi.org/10.1109/ISPASS48437.2020.00014` · `https://doi.org/10.1145/3524059.3532396` · `https://doi.org/10.1109/IISWC47752.2019.9042166` |
| `W1-P11` | Nuno P. Lopes, Juneyoung Lee, Chung-Kil Hur, Zhengyang Liu & John Regehr | `2021` | `Alive2`: Bounded Translation Validation for LLVM | ACM SIGPLAN PLDI 2021 | `https://doi.org/10.1145/3453483.3454030` |
| `W1-P12` | Reinhard Wilhelm et al. (2008); Yau-Tsun Steven Li & Sharad Malik (1995); Liliana Cucu-Grosjean et al. (2012) | `1995 / 2008 / 2012` | `WCET`, `IPET` & Probabilistic `pWCET` (`EVT`) | ACM LCTES/DAC 1995; ACM TECS 7(3) 2008; IEEE ECRTS 2012 | `https://doi.org/10.1145/216633.216666` · `https://doi.org/10.1145/1347375.1347389` · `https://doi.org/10.1109/ECRTS.2012.31` |
| `W1-P13` *(aliases: `W4-P01`)* | Jan Hoffmann & Steffen Jost (2022); Qihao Lian & Di Wang (2025) | `2022 / 2025` | Automatic Amortized Resource Analysis (`AARA`/`RaML` & `RaRust`) | Mathematical Structures in Computer Science (2022); PACMPL OOPSLA 2025 | `https://doi.org/10.1017/S0960129521000487` · `https://doi.org/10.1145/3720492` |
| `W1-P14` | Theofilos Petsios, Jason Zhao, Angelos D. Keromytis & Suman Jana (2017); Caroline Lemieux, Rohan Padhye, Koushik Sen & Dawn Song (2018); Simon F. Goldsmith, Alex Aiken & Daniel S. Wilkerson (2007) | `2007 / 2017 / 2018` | Algorithmic Complexity Fuzzing (`SlowFuzz`, `PerfFuzz`) & Empirical `Big-O` (`trend-prof`) | ACM ESEC/FSE 2007; ACM CCS 2017; ACM ISSTA 2018 | `https://doi.org/10.1145/1287624.1287681` · `https://doi.org/10.1145/3133956.3134073` · `https://doi.org/10.1145/3213846.3213874` |
| `W1-P15` | Oscar Reparaz, Josep Balasch & Ingrid Verbauwhede (2017); Martin Dunsche et al. (2024, 2025/2026) | `2017` / `2024` / `2026` | Statistical Timing Side-Channel Testing (`dudect`, `RTLF`, `SILENT`) | IEEE DATE 2017; 33rd USENIX Security 2024; ESORICS 2026 (Springer LNCS, `2026-10-08`) | https://doi.org/10.23919/DATE.2017.7927267 \| https://doi.org/10.5281/zenodo.10817685 \| https://doi.org/10.1007/978-3-032-38692-2_1 \| https://doi.org/10.48550/arXiv.2504.19821 |
| `W1-P16` | José Bacelar Almeida, Manuel Barbosa, Gilles Barthe, François Dupressoir & Michael Emmi (2016); Lesly-Ann Daniel, Sébastien Bardin & Tamara Rezk (2020) | `2016 / 2020` | Formal & Binary Constant-Time Verification (`ct-verif` & `Binsec/Rel`) | 25th USENIX Security Symposium 2016; IEEE Symposium on Security and Privacy (S&P 2020) | `https://doi.org/10.1109/SP40000.2020.00074` (Binsec/Rel; `ct-verif`: `https://github.com/imdea-software/verifying-constant-time`) |
| `W1-P17` | Boru Chen, Yingchen Wang, Pradyumna Shome, Christopher W. Fletcher, David Kohlbrenner, Riccardo Paccagnella & Daniel Genkin (2024); Yingchen Wang et al. (2023) | `2023 / 2024` | Microarchitectural Constant-Time Breakers (`GoFetch` DMP & `Hertzbleed` DVFS) | IEEE Micro 2023 (`Hertzbleed`); 33rd USENIX Security Symposium 2024 (`GoFetch`) | `https://doi.org/10.1109/MM.2023.3274619` · `https://www.usenix.org/conference/usenixsecurity24/presentation/chen-boru` |
| `W1-P18` | Benedict Herzog, Stefan Reif, Julian Preis, Wolfgang Schröder-Preikschat & Timo Hönig (2021); Hsuan-Chi Kuo et al. (2022); Johannes Wikner & Kaveh Razavi (2022); Kha Dinh Duy, Kyuwon Cho, Taehyun Noh & Hojoon Lee (2023) | `2021 / 2022 / 2023` | Quantified Performance & Energy Overhead of Hardware Security Mitigations (`Spectre`/`Meltdown`/`Retbleed`/`ITS`/`PAC`/`CET`) | ACM EuroSec 2021; ACM EuroSys 2022 (`KFuse`); 31st USENIX Security 2022 (`Retbleed`); ACM CCS 2023 (`Capacity`) | `https://doi.org/10.1145/3447852.3458721` · `https://doi.org/10.1145/3492321.3519562` · `https://www.usenix.org/conference/usenixsecurity22/presentation/wikner` · `https://doi.org/10.1145/3576915.3623079` |
| `W2-P01` | Ravi Bhargava, Benjamin Serebrin, Francesco Spadini & Srilatha Manne | `2008` | Accelerating Two-Dimensional Page Walks for Virtualized Systems (`EPT`/`NPT`) | ACM ASPLOS XIII (`2008`) | `https://doi.org/10.1145/1346281.1346286` *(SIGOPS/SIGPLAN issue reprint `10.1145/1353536.1346286`; Tier-1 verified `2026-12-09`)* |
| `W2-P02` | Emery D. Berger, Kathryn S. McKinley, Robert D. Blumofe & Paul R. Wilson | `2000` | Hoard: A Scalable Memory Allocator for Multithreaded Applications | ACM ASPLOS-IX (`2000`) | `https://doi.org/10.1145/378993.379232` *(Absorbed `2026-12-04 GLOSS §6.1 L717`)* |
| `W2-P03` | Daan Leijen, Benjamin Zorn & Leonardo de Moura | `2019` | Mimalloc: Free List Sharding in Action | APLAS `2019` (LNCS, Springer) / Microsoft Research | `https://doi.org/10.1007/978-3-030-34175-6_13` *(Absorbed `2026-12-04 GLOSS §6.1 L769`, non-regression check `T3-C06`: all three co-authors preserved)* |
| `W2-P04` | Hasan Al Maruf, Hao Wang, Abhishek Dhanotia, Johannes Weiner, Niket Agarwal, Pallab Bhattacharya, Chris Petersen, Mosharaf Chowdhury, Shobhit Kanaujia & Prakash Chauhan | `2023` | TPP: Transparent Page Placement for CXL-Enabled Tiered-Memory | ACM ASPLOS `2023` | `https://doi.org/10.1145/3582016.3582063` *(Tier-1 verified `2026-12-09`; follow-on 2025–2026 baselines: `Melody` ASPLOS 2025 `10.1145/3676641.3715987` across `265` workloads/`4` devices/`5` CPUs and `CAMP` ASPLOS 2026 `10.1145/3779212.3790201` per `2026-12-04 SOTA §2.3.6 L763`)* |
| `W2-P05` | Liang Luo, Akshitha Sriraman, Brooke Fugate, Shiliang Hu, Gilles Pokam, Chris J. Newburn & Joseph Devietti | `2016` | LASER: Light, Accurate Sharing dEtection and Repair | IEEE HPCA `2016` | `https://doi.org/10.1109/HPCA.2016.7446070` *(Fixed DOI preserved per `BASELINE §4.1` & `2026-12-04 SOTA §2.2.2 L587`)* |
| `W2-P06` | Carl A. Waldspurger, Nohhyun Park, Alexander Garthwaite & Irfan Ahmad | `2015` | Efficient MRC Construction with `SHARDS` | USENIX FAST `2015` | `https://www.usenix.org/conference/fast15/technical-sessions/presentation/waldspurger` *(Absorbed `2026-12-04 GLOSS §6.1 L805`)* |
| `W2-P07` | Juncheng Yang, Yazhuo Zhang, Ziyue Qiu, Yao Yue & K. V. Rashmi | `2023` | FIFO Queues are All You Need for Cache Eviction (`S3-FIFO`) | ACM SOSP `2023` | `https://doi.org/10.1145/3600006.3613147` *(Tier-1 verified `2026-12-09`; companion web-cache policies: `SIEVE` Zhang et al. USENIX NSDI 2024 `https://www.usenix.org/conference/nsdi24/presentation/zhang-yazhuo` [`1,559` traces, up to `63.2%` lower miss ratio than `ARC`, `2×` 16-thread LRU throughput, `< 20` LoC], `W-TinyLFU` Einziger, Friedman & Manes ACM TOS 2017 `10.1145/3149371`, and `ARC` Megiddo & Modha FAST 2003)* |
| `W2-P08` | Ion Stoica & Hussein Abdel-Wahab | `1995` | Earliest Eligible Virtual Deadline First (`EEVDF`) | Old Dominion University Technical Report `TR-95-22` (`1995`; adopted as Linux mainline default CPU scheduler in **Linux `6.6`**, `2023`, replacing CFS) | `https://docs.kernel.org/scheduler/sched-eevdf.html` *(official Linux kernel scheduler documentation; Tier-1 verified `2026-12-09`)* |
| `W2-P09` | Jörg Schad, Jens Dittrich & Jorge-Arnulfo Quiané-Ruiz | `2010` | Runtime Measurements in the Cloud: Observing, Analyzing, and Reducing Variance | Proceedings of the VLDB Endowment (`PVLDB`), Vol. 3, Issues 1–2 (`2010`) | `https://doi.org/10.14778/1920841.1920902` *(Tier-1 verified `2026-12-09`; modern cloud-network successor: Uta et al., USENIX NSDI 2020, `https://www.usenix.org/conference/nsdi20/presentation/uta`, Zenodo DOI `10.5281/zenodo.3576604`)* |
| `W2-P11` | Storage Networking Industry Association (SNIA) Solid State Storage Technical Work Group | `2020` | SNIA Solid State Storage Performance Test Specification (`SSS PTS 2.0.2`) | SNIA Technical Standard (`Version 2.0.2`, released `2020-10-01`) | `https://www.snia.org/pts` *(Release date `2020-10-01` and exact excursion/slope formulas Tier-1 verified `2026-12-09`; absorbed `2026-12-04 SOTA §2.2.3 L609`)* |
| `W2-P12` | Toke Høiland-Jørgensen, Jesper Dangaard Brouer, Daniel Borkmann, John Fastabend, Tom Herbert, David Ahern & David Miller | `2018` | The eXpress Data Path (`XDP`): Fast Programmable Packet Processing in the Operating System Kernel | ACM CoNEXT `2018` | `https://doi.org/10.1145/3281411.3281443` *(Tier-1 verified `2026-12-09`)* |
| `W2-P13` | Neal Cardwell, Yuchung Cheng, C. Stephen Gunn, Soheil Hassas Yeganeh & Van Jacobson | `2017` | `BBR`: Congestion-Based Congestion Control | Communications of the ACM, Vol. 60, No. 2, pp. 58–66 (`2017`; initial ACM Queue `10.1145/3012426.3022184`, `2016`; ongoing `BBRv3` IETF draft `draft-cardwell-iccrg-bbr-congestion-control` Tier-1 verified `2026-12-09`) | `https://doi.org/10.1145/3009824` *(Absorbed `2026-12-04 GLOSS §6.1 L721`)* |
| `W2-P14` | Xumiao Zhang, Shuowei Jin, Yi He, Ahmad Hassan, Z. Morley Mao, Feng Qian & Zhi-Li Zhang | `2024` | `QUIC` is not Quick Enough over Fast Internet | Proceedings of the ACM Web Conference `2024` (`WWW '24`), pp. 2713–2722 | `https://doi.org/10.1145/3589334.3645323` *(arXiv `2310.09423`, Tier-1 verified `2026-12-09`; expands `2026-12-04 SOTA §2.2.3 L610`)* |
| `W2-P15` | Charlie Curtsinger & Emery D. Berger | `2015` | `Coz`: Finding Code that Counts with Causal Profiling | ACM SOSP `2015` (Best Paper Award) | `https://doi.org/10.1145/2815400.2815409` *(arXiv `1608.03676`; overhead `17.6%` mean / `0.1%`–`65%` range Tier-1 verified `2026-12-09`)* |
| `W2-P16` | Minwoo Ahn, Jeongmin Han, Youngjin Kwon & Jinkyu Jeong | `2024` | Identifying On-/Off-CPU Bottlenecks Together with Blocked Samples (`BCOZ` & `bperf`) | USENIX OSDI `2024` | `https://www.usenix.org/conference/osdi24/presentation/ahn` *(Artifact `https://github.com/s3yonsei/blocked_samples`, Tier-1 verified `2026-12-09`; expands `2026-12-04 SOTA §2.2.4 L613`)* |
| `W2-P17` | Brendan Gregg | `2016` | The Flame Graph | Communications of the ACM, Vol. 59, No. 6, pp. 48–57 (`2016`) | `https://doi.org/10.1145/2909476` *(Absorbed `2026-12-04 SOTA §2.2.4 L614`, `GLOSS §6.1 L746`)* |
| `W2-P18` | Dave Dice & Alex Kogan | `2019` | `BRAVO`: Biased Locking for Reader-Writer Locks | USENIX ATC `2019` | `https://www.usenix.org/conference/atc19/presentation/dice` *(Tier-1 verified `2026-12-09`; canonical `rwlock` `HITM` collapse reference per `2026-12-04 SOTA §2.2.4 L624`; companion lock/wait references: David, Guerraoui & Trigonakis SOSP 2013 `10.1145/2517349.2522714` across 9 mutex locks, `SyncPerf` EuroSys 2017 `10.1145/3064176.3064186`, `Free-Lunch Profiler` OOPSLA 2014 `10.1145/2660193.2660210`, and `wPerf` Zhou et al. USENIX OSDI 2018 `https://www.usenix.org/conference/osdi18/presentation/zhou`)* |
| `W3-P01` | John D. C. Little (1961); Shaler Stidham, Jr. (1974) | `1961` / `1974` | Little's Law & Sample-Path Proof (Little 1961; Stidham 1974) | *Operations Research*, 9(3), 383–387 (1961); *Operations Research*, 22(2), 417–421 (1974) | `https://doi.org/10.1287/opre.9.3.383` · `https://doi.org/10.1287/opre.22.2.417` |
| `W3-P02` | Gene M. Amdahl (1967); John L. Gustafson (1988) | `1967` / `1988` | Amdahl's Law (Strong Scaling) & Gustafson's Law (Weak Scaling) | AFIPS Spring Joint Computer Conference (1967), 483–485; *Communications of the ACM*, 31(5), 532–533 (1988) | `https://doi.org/10.1145/1465482.1465560` · `https://doi.org/10.1145/42411.42415` |
| `W3-P03` | Neil J. Gunther (1993/2008); J. F. C. Kingman (1961) | `1961` / `2008` | Universal Scalability Law (`USL`) & Kingman Heavy-Traffic Approximation (`VUT`) | *Math. Proc. Cambridge Philosophical Society*, 57(4), 902–904 (1961); arXiv preprint (2008) | `https://doi.org/10.1017/S0305004100036094` · `https://arxiv.org/abs/0808.1431` |
| `W3-P04` | J. R. Jackson (1957); F. Baskett, K. M. Chandy, R. R. Muntz & F. G. Palacios (1975); M. Reiser & S. S. Lavenberg (1980); J. A. Rolia & K. C. Sevcik (1995) | `1957`–`1995` | Queueing Networks: `Jackson`, `BCMP`, `MVA` & Layered Queueing Networks (`LQN`) | *Operations Research* 5(4) (1957); *JACM* 22(2) (1975); *JACM* 27(2) (1980, corrigendum `10.1145/322261.322275`); *IEEE TSE* 21(8) (1995) | `https://doi.org/10.1287/opre.5.4.518` · `https://doi.org/10.1145/321879.321887` · `https://doi.org/10.1145/322186.322195` · `https://doi.org/10.1109/32.403785` |
| `W3-P05` | Jeffrey Dean & Luiz André Barroso | `2013` | *The Tail at Scale* (Fan-Out Amplification & Hedged/Tied Requests) | *Communications of the ACM*, 56(2), 74–80 | `https://doi.org/10.1145/2408776.2408794` |
| `W3-P06` | Bianca Schroeder, Adam Wierman & Mor Harchol-Balter (2006); Amit Das, Anant Goyal, Yug Mittal, Saurabh Jha, Chirag C. Shetty & Indranil Gupta (2026) | `2006` / `2026` | Open vs Closed Load Models & *Load Fiction* | USENIX NSDI '06 (2006); ACM Symposium on Cloud Computing (SoCC '26) (2026) | https://www.usenix.org/legacy/events/nsdi06/ \| https://doi.org/10.1145/3828161.3857900 |
| `W3-P07` | Nathan Bronson et al. (2021); Lexiang Huang et al. (2022); Kathleen Nichols & Van Jacobson (2012, RFC 8289); Ben Maurer (2015) | `2012`–`2022` | Metastable Failures, `CoDel` (RFC 8289) & Server-Side Adaptive `LIFO` | ACM HotOS '21; USENIX OSDI '22; *ACM Queue* 10(5) / IETF RFC 8289; *ACM Queue* 13(8), 30–46 (CACM 58(11)) | `https://doi.org/10.1145/3458336.3465286` · `https://www.usenix.org/conference/osdi22/presentation/huang-lexiang` · `https://doi.org/10.1145/2208917.2209336` · `https://www.rfc-editor.org/rfc/rfc8289` · `https://doi.org/10.1145/2838344.2839461` |
| `W3-P09` | Tomas Kalibera & Richard Jones | `2013` / `2020` | Multi-Level Hierarchical Benchmarking & Effect-Size Confidence Intervals (Kalibera & Jones) | ACM SIGPLAN ISMM '13 (2013); Kent Tech Report 2012 / arXiv (2020) | `https://doi.org/10.1145/2464157.2464160` · `https://arxiv.org/abs/2007.10899` |
| `W3-P11` | Torsten Hoefler & Roberto Belli (2015); Avishay Traeger, Erez Zadok, Nikolai Joukov & Charles P. Wright (2008) | `2008` / `2015` | Twelve Scientific Benchmarking Rules & Storage Benchmarking Pathologies | ACM/IEEE SC '15 (2015); *ACM Transactions on Storage (TOS)*, 4(2), Art. 5 (2008) | `https://doi.org/10.1145/2807591.2807644` · `https://doi.org/10.1145/1367829.1367831` |
| `W3-P12` | P. J. Fleming & J. J. Wallace (1986); J. E. Smith (1988); John R. Mashey (2004); D. Citron, A. Hurani & A. Gnadrey (2006); Lieven Eeckhout (2024) | `1986`–`2024` | "War of the Benchmark Means" & Equal-Work/Equal-Time Harmonic Speedup | *CACM* 29(3) (1986); *CACM* 31(10) (1988); *ACM SIGARCH CAN* 32(4) (2004); *ACM SIGARCH CAN* 34(4) (2006); *IEEE Computer Architecture Letters (CAL)*, 23(1) (2024) | `https://doi.org/10.1145/5666.5673` · `https://doi.org/10.1145/63039.63043` · `https://doi.org/10.1145/1040136.1040137` · `https://doi.org/10.1145/1186736.1186738` · `https://doi.org/10.1109/LCA.2024.3361925` |
| `W3-P13` | Erik van der Kouwe, Gernot Heiser, Dennis Andriesse, Herbert Bos & Cristiano Giuffrida (2019); E. D. Berger, S. M. Blackburn, M. Hauswirth & M. Hicks (ACM SIGPLAN); ACM (2020); SPEC (2017+) | `2017`–`2020` | Systems Benchmarking Crimes, ACM SIGPLAN 7-Part Checklist, ACM Badging v1.1 & SPEC CPU 2017 Rules | IEEE EuroS&P '19; ACM SIGPLAN Empirical Evaluation Guidelines; ACM Artifact Review and Badging Policy v1.1 (Aug 24, 2020); SPEC CPU 2017 Run & Reporting Rules | `https://doi.org/10.1109/EuroSP.2019.00031` · `https://raw.githubusercontent.com/SIGPLAN/empirical-evaluation/master/checklist/checklist.pdf` · `https://www.acm.org/publications/policies/artifact-review-and-badging-current` · `https://www.spec.org/cpu2017/Docs/runrules.html` |
| `W3-P14` *(aliases: `W4-P03`)* | Lubomír Bulej, Vojtěch Horký, Petr Tůma, François Farquet & Aleksandar Prokopec (2020); Aleksander Maricq et al. (2018); Marios Kogias, Stephen Mallon & Edouard Bugnion (2019) | `2018`–`2020` | Cloud Noise Taming: `Duet Benchmarking`, Maricq (OSDI 2018) & `Lancet` (ATC 2019) | ACM/SPEC ICPE '20, 100–107; USENIX OSDI '18; USENIX ATC '19, 881–896 | `https://doi.org/10.1145/3358960.3379132` · `https://www.usenix.org/conference/osdi18/presentation/maricq` · `https://www.usenix.org/conference/atc19/presentation/kogias-lancet` |
| `W3-P15` | Will E. Leland, Murad S. Taqqu, Walter Willinger & Daniel V. Wilson (1994); Lee Breslau, Pei Cao, Li Fan, Graham Phillips & Scott Shenker (1999); Marilyn Strathern (1997) | `1994`–`1999` | Self-Similar Arrivals, Zipfian Workload Skew & Goodhart's Law | *IEEE/ACM Trans. Networking*, 2(1), 1–15 (1994); IEEE INFOCOM '99, 126–134 (1999); *European Review*, 5(3), 305–321 (1997) | `https://doi.org/10.1109/90.282603` · `https://doi.org/10.1109/INFCOM.1999.749260` · `https://doi.org/10.1002/(SICI)1234-981X(199707)5:3<305::AID-EURO184>3.0.CO;2-4` |
| `W3-P16` | Edgar Brunner & Ullrich Munzel (2000); Karin Neubert & Edgar Brunner (2007) | `2000` / `2007` | Non-Parametric Behrens–Fisher: `Brunner–Munzel` & Studentized Permutation | *Biometrical Journal*, 42(1), 17–25 (2000); *Computational Statistics & Data Analysis*, 51(10), 5192–5204 (2007) | `https://doi.org/10.1002/(SICI)1521-4036(200001)42:1<17::AID-BIMJ17>3.0.CO;2-U` · `https://doi.org/10.1016/j.csda.2006.05.024` |
| `W3-P17` | N. Cliff (1993); A. Vargha & H. D. Delaney (2000); J. L. Hodges & E. L. Lehmann (1963); F. E. Harrell & C. E. Davis (1982); R. J. Hyndman & Y. Fan (1996) | `1963`–`2000` | Ordinal Effect Sizes, Robust Location & Quantile Estimators | *Psychol. Bull.* 114(3); *JEBS* 25(2); *Ann. Math. Stat.* 34(2); *Biometrika* 69(3); *The American Statistician* 50(4), 361–365 | `https://doi.org/10.1037/0033-2909.114.3.494` · `https://doi.org/10.3102/10769986025002101` · `https://doi.org/10.1214/aoms/1177704172` · `https://doi.org/10.1093/biomet/69.3.635` · `https://doi.org/10.1080/00031305.1996.10473566` |
| `W3-P18` | S. Holm (1979); Y. Benjamini & Y. Hochberg (1995); Y. Benjamini & D. Yekutieli (2001); B. Phipson & G. K. Smyth (2010); J. M. Lachin (1999); W. J. Rogan & B. Gladen (1978) | `1978`–`2010` | Multiplicity Control (`Holm`/`BH`/`BY`), Exact Permutations, Worst-Rank & Prevalence Calibration | *Scand. J. Stat.* 6(2); *JRSS-B* 57(1); *Ann. Stat.* 29(4); *SAGMB* 9(1); *Controlled Clinical Trials* 20(5); *Am. J. Epidemiol.* 107(1) | `https://www.jstor.org/stable/4615733` · `https://doi.org/10.1111/j.2517-6161.1995.tb02031.x` · `https://doi.org/10.1214/aos/1013699998` · `https://doi.org/10.2202/1544-6115.1585` · `https://doi.org/10.1016/s0197-2456(99)00022-7` · `https://doi.org/10.1093/oxfordjournals.aje.a112510` |
| `W3-P19` | Donald J. Schuirmann (1987); Daniël Lakens (2017); John K. Kruschke (2018) | `1987` / `2017` / `2018` | Equivalence Testing (`TOST` & Bayesian `HDI + ROPE`) | *J. Pharmacokinet. Biopharm.* 15(6), 657–680; *SPPS* 8(4), 355–362; *AMPPS* 1(2), 270–280 | `https://doi.org/10.1007/BF01068419` · `https://doi.org/10.1177/1948550617697177` · `https://doi.org/10.1177/2515245918771304` |
| `W3-P20` | Johari, Koomen, Pekelis & Walsh (2022); Howard, Ramdas, McAuliffe & Sekhon (2021); Wang & Ramdas (2022); Ramdas et al. (2023); Pérez-Ortiz et al. (2024) | 2021–2024 | Always-Valid Inference (`mSPRT`), Confidence Sequences & Safe `e-Values` | Operations Research 2022; Annals of Statistics 2021; JRSS-B 2022; Statistical Science 2023 *(Lindon et al. KDD 2022 split to canonical `W11-P15`)* | https://doi.org/10.1287/opre.2021.2135 \| https://doi.org/10.1214/20-AOS1991 \| https://doi.org/10.1111/rssb.12489 \| https://doi.org/10.1214/23-STS894 |
| `W3-P21` | M. Greenwald & S. Khanna (2001); G. Cormode et al. (2005); Z. Karnin, K. Lang & E. Liberty (2016); C. Masson, J. E. Rim & H. K. Lee (2019); T. Dunning & O. Ertl (2019); G. Cormode, Z. Karnin, E. Liberty, J. Thaler & P. Veselý (2021) | `2001`–`2021` | Streaming & Mergeable Quantile Sketches (`GK`, `CKMS`, `KLL`, `DDSketch`, `t-digest`, `ReqSketch`) | ACM SIGMOD '01; IEEE ICDE '05; IEEE FOCS '16; PVLDB 12(12); arXiv (2019); ACM PODS '21 | `https://doi.org/10.1145/375663.375670` · `https://doi.org/10.1109/ICDE.2005.55` · `https://arxiv.org/abs/1603.05346` · `https://doi.org/10.14778/3352063.3352135` · `https://arxiv.org/abs/1902.04023` · `https://doi.org/10.1145/3452021.3458323` |
| `W3-P22` | A. C. Davison & R. L. Smith (1990); Orangel Azuaje & Ana Aguiar (2026) | `1990` / `2026` | Extreme Value Theory (`POT`/`GPD`) & *Modeling Extreme End-to-End Delays for Availability Assessment on Latency Datasets* | *JRSS-B*, 52(3), 393–442 (1990); *Proceedings of the 17th ACM/SPEC ICPE*, pp. 162–169 (`2026-05-03`, `CC-BY`) *(`X2-D01`: replaces proceedings-volume DOI)* | https://doi.org/10.1111/j.2517-6161.1990.tb01796.x \| https://doi.org/10.1145/3777884.3797817 |
| `W3-P23` | R. E. Kass & A. E. Raftery (1995); `HyPerf` Authors (2026); J. Lei et al. (2018); Y. Romano, E. Patterson & E. J. Candès (2019); M. Jahns et al. (2026) | `1995`–`2026` | Hierarchical Bayesian (`HyPerf`), Bayes Factors & Conformal Prediction (`CQR`) | *JASA* 90(430); IEEE/ACM ICSE '26; *JASA* 113(523); NeurIPS '19; IEEE/ACM ASE '26 | `https://doi.org/10.1080/01621459.1995.10476572` · `https://doi.org/10.1145/3744916.3773131` · `https://arxiv.org/abs/1604.04173` · `https://arxiv.org/abs/1905.03222` · `https://doi.org/10.1145/3832783.3837425` |
| `W3-P24` | Judea Pearl (1995); Alex Deng, Ya Xu, Ron Kohavi & Toby Walker (2013); Norbert Siegmund et al. (2015); Md Shahriar Iqbal et al. (`Unicorn`, 2022) | `1995`–`2022` | Causal Performance Attribution (`DAG`, `do`-Calculus, `Unicorn`), `PIM` & `CUPED` | *Biometrika* 82(4), 669–688; ACM WSDM '13; ACM ESEC/FSE '15, 284–294; ACM EuroSys '22 | `https://doi.org/10.1093/biomet/82.4.669` · `https://doi.org/10.1145/2433396.2433413` · `https://doi.org/10.1145/2786805.2786845` · `https://doi.org/10.1145/3492321.3519575` |
| `W3-P25` | D. S. Matteson & N. A. James (2014); N. A. James, A. Kejariwal & D. S. Matteson (2014); R. Killick, P. Fearnhead & I. A. Eckley (2012); P. Fryzlewicz (2014); R. P. Adams & D. J. C. MacKay (2007) | `2007`–`2014` | Foundational Change-Point Detection Algorithms (`E-Divisive`, `EDM`, `PELT`, `WBS`, `BOCPD`) | *JASA* 109(505), 334–345; arXiv (2014); *JASA* 107(500), 1590–1598; *Ann. Stat.* 42(6), 2243–2281; arXiv (2007) | `https://doi.org/10.1080/01621459.2013.849605` · `https://arxiv.org/abs/1411.7955` · `https://doi.org/10.1080/01621459.2012.737745` · `https://doi.org/10.1214/14-AOS1245` · `https://arxiv.org/abs/0710.3742` |
| `W3-P26` | ServiceLab Authors (NSDI 2024); Atropos Authors (2025); Mohamed Bilel Besbes, Gregory Mierzwinski et al. (Mozilla, 2026) | 2024–2026 | Industrial CI Regression & Telemetry Case Studies (`ServiceLab` 2024, `Atropos` 2025, Mozilla Firefox CPD 2026) | USENIX NSDI 2024 / Systems Conferences & Mozilla Perf Docs *(Daly 2020/2021, Otava 2023/2025, FBDetect 2024, CockroachDB 2026 split to canonical `W12-P01`, `W12-P02`, `W12-P03`, `W12-P06`, `W12-P07`)* | https://arxiv.org/abs/2606.18377 \| https://firefox-source-docs.mozilla.org/performance/ *(canonical split per `V2 §1.3`)* |
| `W4-P04` | Konstantin Serebryany, Derek Bruening, Alexander Potapenko, Dmitriy Vyukov | `2012` | AddressSanitizer: A Fast Address Sanity Checker | USENIX Annual Technical Conference (USENIX ATC '12) | `https://www.usenix.org/conference/atc12/technical-sessions/presentation/serebryany` |
| `W4-P05` | Richard Smith, Gor Nishanov | `2018` | HALO: Coroutine Heap Allocation eLision Optimization (`P0981R0`) | ISO/IEC JTC1/SC22/WG21 (C++ Standards Committee) | `https://www.open-std.org/jtc1/sc22/wg21/docs/papers/2018/p0981r0.html` |
| `W4-P06` | Herb Sutter | `2019` | Zero-Overhead Deterministic Exceptions: Throwing Values (`P0709R4`) | ISO/IEC JTC1/SC22/WG21 (C++ Standards Committee) | `https://www.open-std.org/jtc1/sc22/wg21/docs/papers/2019/p0709r4.pdf` |
| `W4-P07` | Thomas Neumann | `2022` | C++ Exceptions Are Becoming More and More Problematic (`P2544R0`) | ISO/IEC JTC1/SC22/WG21 (C++ Standards Committee) | `https://www.open-std.org/jtc1/sc22/wg21/docs/papers/2022/p2544r0.html` |
| `W4-P08` | Pablo Halpern (`N3916`, 2014); Beman Dawes & Alisdair Meredith (`P0220R1`, 2016) | `2016` | Polymorphic Memory Resources (`N3916` / `P0220R1`, C++17 `<memory_resource>`) | ISO/IEC JTC1/SC22/WG21 (adopted into C++17) | `https://wg21.link/n3916` · `https://www.open-std.org/jtc1/sc22/wg21/docs/papers/2016/p0220r1.html` |
| `W4-P09` | Andreas Haas, Andreas Rossberg, Derek Schuff, Ben L. Titzer, Dan Gohman, Luke Wagner, Alon Zakai, J.F. Bastien, Michael Holman | `2017` | Bringing the Web up to Speed with WebAssembly | ACM SIGPLAN Conference on Programming Language Design and Implementation (PLDI 2017) | `https://doi.org/10.1145/3062341.3062363` |
| `W4-P10` | Abhinav Jangda, Bobby Powers, Emery D. Berger, Arjun Guha | `2019` | Not So Fast: Analyzing the Performance of WebAssembly vs. Native Code | USENIX Annual Technical Conference (USENIX ATC '19) | `https://www.usenix.org/conference/atc19/presentation/jangda` |
| `W4-P11` | Shravan Narayan, Craig Disselkoen, Daniel Moghimi, Sunjay Cauligi, Evan Johnson, Zhao Gang, Anjo Vahldiek-Oberwagner, Ravi Sahita, Hovav Shacham, Dean Tullsen, Deian Stefan | `2021` | Swivel: Hardening WebAssembly against Spectre | 30th USENIX Security Symposium (USENIX Security '21) | `https://www.usenix.org/conference/usenixsecurity21/presentation/narayan` |
| `W4-P12` | Ben L. Titzer | `2022` | A Fast In-Place Interpreter for WebAssembly | PACMPL, OOPSLA 2022 | `https://doi.org/10.1145/3563311` |
| `W4-P13` | W3C WebAssembly Community Group & Bytecode Alliance WASI Subgroup | `2024–2026` | W3C WebAssembly 3.0 & WASI 0.2 / 0.3 Component Model Standards | W3C WebAssembly Specifications (`2.0` / `3.0`) & WASI Standard (`0.2` Jan 2024; `0.3` Jun 2026) | `https://webassembly.org/` · `https://wasi.dev/` |
| `W4-P14` | Apple Swift Team & Swift Evolution (`SE-0377`, `SE-0390`, WWDC16 #416, WWDC21 #10254, WWDC24 #10217) | `2016–2026` | Swift Ownership, Value Layout & Concurrency Performance Architecture | Swift Evolution Proposals & Apple WWDC Technical Sessions (`Swift 6.0`–`6.4`) | `https://www.swift.org/` |
| `W5-P01` *(aliases: `W6-P03`, `W3-P08`)* | Edd Barrett, Carl Friedrich Bolz-Tereick, Rebecca Killick, Sarah Mount & Laurence Tratt | `2017` | Barrett et al. (2017) — *Virtual Machine Warmup Blows Hot and Cold* (`Krun`) | PACMPL, Vol. 1, OOPSLA 2017, Article 52 | `https://doi.org/10.1145/3133876` \| `https://arxiv.org/abs/1602.00602` *(Tier-2 verified in `2026-12-04 GLOSS §6.1 #12`)* |
| `W5-P02` *(aliases: `W3-P08`)* | Luca Traini, Vittorio Cortellessa, Daniele Di Pompeo & Michele Tucci | `2023` (online Nov 2022) | Traini et al. (2023) — *Towards Effective Assessment of Steady State Performance in Java Software* | Empirical Software Engineering (EMSE), Vol. 28, Article 13 | `https://doi.org/10.1007/s10664-022-10247-x` \| `https://arxiv.org/abs/2209.15369` *(Tier-2 verified in `2026-12-04 GLOSS §6.1 #99`)* |
| `W5-P03` | Todd Mytkowicz, Amer Diwan, Matthias Hauswirth & Peter F. Sweeney | `2010` | Mytkowicz et al. (2010) — *Evaluating the Accuracy of Java Profilers* (`Safepoint Bias`) | ACM SIGPLAN PLDI 2010 | `https://doi.org/10.1145/1806596.1806618` *(Tier-2 verified in `2026-12-04 GLOSS §6.1 #84`)* |
| `W5-P04` | Perry Cheng & Guy E. Blelloch | `2001` | Cheng & Blelloch (2001) — *A Parallel, Real-Time Garbage Collector* (`MMU(w)`) | ACM SIGPLAN PLDI 2001 | `https://doi.org/10.1145/378795.378823` *(Tier-2 verified in `2026-12-04 GLOSS §6.1 #24`)* |
| `W5-P05` | Zixian Cai, Stephen M. Blackburn, Michael D. Bond & Martin Maas | `2022` | Cai, Blackburn, Bond & Maas (2022) — *Distilling the Real Cost of Production Garbage Collectors* (`LBO`) | IEEE ISPASS 2022 | `https://doi.org/10.1109/ISPASS55109.2022.00005` *(Tier-1 verified authors + DOI on `2026-12-09`; Tier-2 in `2026-12-04 GLOSS §6.1 #134`)* |
| `W5-P06` | Stephen M. Blackburn, Zixian Cai, Rui Chen, Xi Yang, John Zhang & John Zigman | `2025` | Blackburn et al. (2025) — *Rethinking Java Performance Analysis* (`DaCapo Chopin`) | ACM ASPLOS 2025 | `https://doi.org/10.1145/3669940.3707217` *(Tier-1 verified on `2026-12-09`)* |
| `W5-P07` *(aliases: `W3-P08`)* | Andy Georges, Dries Buytaert & Lieven Eeckhout | `2007` | Georges, Buytaert & Eeckhout (2007) — *Statistically Rigorous Java Performance Evaluation* | ACM SIGPLAN OOPSLA 2007 *(10-Year Most Influential Paper Award 2017)* | `https://doi.org/10.1145/1297027.1297033` *(Tier-2 verified in `2026-12-04 GLOSS §6.1 #41`)* |
| `W5-P08` | Diego Costa, Cor-Paul Bezemer, Philipp Leitner & Artur Andrzejak | `2021` | Costa et al. (2021) — *What's Wrong with My Benchmark Results? Studying Bad Practices in JMH Benchmarks* | IEEE Transactions on Software Engineering (TSE), Vol. 47, No. 7, pp. 1452–1467 | `https://doi.org/10.1109/TSE.2019.2925345` *(Tier-1 verified on `2026-12-09`)* |
| `W5-P09` | David Detlefs, Christine Flood, Steve Heller & Tony Printezis | `2004` | Detlefs et al. (2004) — *Garbage-First Garbage Collection* (`G1`) | ACM SIGPLAN ISMM 2004 | `https://doi.org/10.1145/1029873.1029879` *(Tier-1 verified on `2026-12-09`)* |
| `W5-P10` | Albert Mingkun Yang & Tobias Wrigstad | `2022` | Yang & Wrigstad (2022) — *Deep Dive into ZGC: A Modern Garbage Collector in OpenJDK* | ACM Transactions on Programming Languages and Systems (TOPLAS), Vol. 44, No. 4 (also MPLR/TOPLAS) | `https://doi.org/10.1145/3538532` *(Tier-1 verified on `2026-12-09`)* |
| `W5-P11` | Christine H. Flood, Roman Kennke, Andrew Dinn, Andrew Haley & Roland Westrelin | `2016` | Flood, Kennke et al. (2016) — *Shenandoah: An Open-Source Concurrent Compacting Garbage Collector for OpenJDK* | ACM PPPJ 2016 | `https://doi.org/10.1145/2972206.2972210` *(Tier-1 verified on `2026-12-09`)* |
| `W5-P12` | Lukas Stadler, Thomas Würthinger & Hanspeter Mössenböck | `2014` | Stadler, Würthinger & Mössenböck (2014) — *Partial Escape Analysis and Scalar Replacement for Java* (`Graal`) | IEEE/ACM CGO 2014 | `https://doi.org/10.1145/2581122.2544157` *(Tier-1 verified on `2026-12-09`)* |
| `W5-P13` | Aleksandar Prokopec, Andrea Rosà, Andrea Leopoldseder, Gilles Duboscq, Petr Tůma, Martin Studener, Lubomír Bulej, Yudi Zheng, Alex Villazón, Doug Simon, Thomas Würthinger & Walter Binder | `2019` | Prokopec et al. (2019) — *Renaissance: Benchmarking Suite for Parallel Applications on the JVM* | ACM SIGPLAN PLDI 2019 | `https://doi.org/10.1145/3314221.3314637` *(Tier-1 verified on `2026-12-09`)* |
| `W6-P01` | Craig Chambers, David Ungar, Elgin Lee | `1989` | Chambers, Ungar & Lee (1989) — *An Efficient Implementation of SELF (Maps / Hidden Classes)* | ACM OOPSLA '89 (*SIGPLAN Notices* 24(10)) | `https://doi.org/10.1145/74877.74884` *(Verified `2026-12-09`)* |
| `W6-P02` | Urs Hölzle, Craig Chambers, David Ungar | `1991` | Hölzle, Chambers & Ungar (1991) — *Polymorphic Inline Caches (PICs)* | ECOOP '91 (LNCS 512, Springer) | `https://doi.org/10.1007/BFb0057013` *(Verified `2026-12-09`)* |
| `W6-P04` | Haoran Xu, Fredrik Kjolstad | `2021` | Xu & Kjolstad (2021) — *Copy-and-Patch Compilation* | PACMPL, Vol. 5, OOPSLA 2021, Article 136 | `https://doi.org/10.1145/3485513` \| `https://arxiv.org/abs/2011.13127` *(DOI verified `2026-12-09`; arXiv absorbed from GLOSS §6.1 #48)* |
| `W6-P05` | Emery D. Berger, Sam Stern, Juan Altmayer Pizzorno | `2023` | Berger, Stern & Altmayer Pizzorno (2023) — *Triangulating Python Performance Issues with Scalene* | 17th USENIX OSDI '23 (*Jay Lepreau Best Paper Award*) | `https://www.usenix.org/conference/osdi23/presentation/berger` *(Tier-2 absorbed from GLOSS §6.1 #36)* |
| `W6-P06` | Carl Friedrich Bolz, Antonio Cuni, Maciej Fijałkowski, Armin Rigo | `2009` | Bolz et al. (2009) — *Tracing the Meta-Level: PyPy's Tracing JIT Compiler* | ACM ICOOOLPS '09 (ECOOP Workshop) | `https://doi.org/10.1145/1565824.1565827` *(Verified `2026-12-09`)* |
| `W6-P07` | Thomas Würthinger, Christian Wimmer, Christian Humer, Andreas Wöß, Lukas Stadler, Chris Seaton, Gilles Duboscq, Doug Simon, Matthias Grimmer | `2017` | Würthinger et al. (2017) — *Practical Partial Evaluation for High-Performance Dynamic Language Runtimes* | ACM SIGPLAN PLDI '17 | `https://doi.org/10.1145/3062341.3062381` *(Verified `2026-12-09`)* |
| `W6-P08` | Maxime Chevalier-Boisvert, Marc Feeley | `2015` | Chevalier-Boisvert & Feeley (2015) — *Lazy Basic Block Versioning (LBBV)* | 29th ECOOP 2015 (LIPIcs Vol. 37) | `https://doi.org/10.4230/LIPIcs.ECOOP.2015.101` *(Verified `2026-12-09`; follow-up ECOOP 2016: `https://doi.org/10.4230/LIPIcs.ECOOP.2016.7`)* |
| `W6-P09` | Maxime Chevalier-Boisvert, Noah Gibbs, Jean-Marie Boussier, Si-Xing Wu, Aaron Patterson, Kevin Newton, John Hawthorn | `2021` | Chevalier-Boisvert et al. (2021) — *YJIT: A Basic Block Versioning JIT Compiler for CRuby* | ACM SIGPLAN VMIL '21 (SPLASH) | `https://doi.org/10.1145/3486606.3486781` *(Verified `2026-12-09`)* |
| `W6-P10` | Maxime Chevalier-Boisvert, Takashi Kokubun, Noah Gibbs, Si Xing (Alan) Wu, Aaron Patterson, Jemma Issroff | `2023` | Chevalier-Boisvert et al. (2023) — *Evaluating YJIT's Performance in a Production Context* | 20th ACM SIGPLAN MPLR 2023 | `https://doi.org/10.1145/3617651.3622982` *(Verified `2026-12-09`)* |
| `W6-P11` | Mark Shannon (`PEP 659`, `PEP 669`), Eric Snow & Eddie Elizondo (`PEP 683`) — Python Software Foundation | `2021–2023` | CPython Specializing, Monitoring & Immortality Standards (`PEP 659` / `PEP 669` / `PEP 683`) | Python Enhancement Proposals (Final — CPython `3.11` / `3.12+`) | `https://peps.python.org/pep-0659/` · `https://peps.python.org/pep-0669/` · `https://peps.python.org/pep-0683/` *(Tier-2 absorbed from GLOSS §6.2 L873–875)* |
| `W6-P12` | Sam Gross (`PEP 703`), CPython Core Team (`PEP 779`, `PEP 744`, `PEP 836`) — Python Software Foundation | `2023–2026` | CPython Concurrency & JIT Trajectory (`PEP 703` / `PEP 779` / `PEP 744` / `PEP 836`) | Python Enhancement Proposals (`PEP 703`/`779` Final `3.13–3.14`; `PEP 744` Frozen `2026-06-05`; `PEP 836` Withdrawn `2026-10-19`) | `https://peps.python.org/pep-0703/` · `https://peps.python.org/pep-0779/` · `https://peps.python.org/pep-0744/` · `https://peps.python.org/pep-0836/` *(Tier-2 absorbed from SOTA §3.5 L1112–1113 & GLOSS §6.2 L879–887)* |
| `W6-P13` | Pablo Galindo Salgado, Matt Wozniski, Łukasz Langa et al. — Python Software Foundation | `2024–2026` | CPython Safe External Profiling & Lazy Import Standards (`PEP 768` / `PEP 799` / `PEP 810`) | Python Enhancement Proposals (Final — CPython `3.14` / `3.15`) | `https://peps.python.org/pep-0768/` · `https://peps.python.org/pep-0799/` · `https://peps.python.org/pep-0810/` *(Tier-2 absorbed from SOTA §3.5 L1114–1117 & GLOSS §6.2 L882–886)* |
| `W6-P14` | Apache Arrow Community (Apache Software Foundation) | `2023–2026` | Apache Arrow C Data & PyCapsule Interface Specification | Apache Arrow Format Specification (Official Standard) | `https://arrow.apache.org/docs/format/CDataInterface/PyCapsuleInterface.html` *(Verified `2026-12-09`)* |
| `W7-P01` | W3C Web Performance Working Group (Yoav Weiss, Michal Mocny, Nicolás Peña Moreno, et al.) | `2026` (living W3C TR) | W3C Largest Contentful Paint (LCP) Specification | W3C Technical Report (`largest-contentful-paint`) | `https://www.w3.org/TR/largest-contentful-paint/` |
| `W7-P02` | W3C Web Performance Working Group (Nicolás Peña Moreno, Michal Mocny, et al.) | `2026` (living W3C TR) | W3C Event Timing API Specification (Basis of `INP`) | W3C Technical Report (`event-timing`) | `https://www.w3.org/TR/event-timing/` |
| `W7-P03` | WICG / Google Chrome Web Performance Team (Steve Kobes, Annie Sullivan, Philip Walton) | `2021–2026` | Layout Instability API & Core Web Vitals `CLS` Session-Window Specification | WICG Draft Community Group Report (`layout-instability`) & `web.dev` Normative CWV Documentation | `https://web.dev/articles/cls` · `https://wicg.github.io/layout-instability/` |
| `W7-P04` | W3C Web Performance Working Group (Noam Rosenthal, Barry Pollard, Michal Mocny) | `2024–2026` | W3C Long Animation Frames (`LoAF`) API Specification | W3C Technical Report (`long-animation-frames`) & Chrome for Developers Docs | `https://www.w3.org/TR/long-animation-frames/` · `https://developer.chrome.com/docs/web-platform/long-animation-frames` |
| `W7-P05` | W3C Web Performance Working Group | `2026` (living W3C TR) | W3C Navigation Timing Level 2 Specification | W3C Technical Report (`navigation-timing-2`) | `https://www.w3.org/TR/navigation-timing-2/` |
| `W7-P06` | W3C CSS Working Group (Tab Atkins, Florian Rivoal, Vladimir Levin) | `2024–2026` | W3C CSS Containment Module Level 2 (`content-visibility`) | W3C Technical Report (`css-contain-2`) | `https://www.w3.org/TR/css-contain-2/` |
| `W7-P07` | Kazuho Oku | `2017` | IETF RFC 8297: An HTTP Status Code for Indicating Hints (`103 Early Hints`) | IETF RFC 8297 (Experimental) | `https://datatracker.ietf.org/doc/html/rfc8297` |
| `W7-P08` | Chromium Rendering Team (Chris Harrelson, Philip Rogers, Steve Kobes, et al.) | `2021–2026` | Blink RenderingNG Architecture & Life of a Pixel | Chrome for Developers Engineering Architecture Series | `https://developer.chrome.com/docs/chromium/renderingng` |
| `W7-P09` | Google Chrome Web Performance Team (Philip Walton, Barry Pollard, Rick Viscomi, Annie Sullivan) | `2020–2026` | Chrome User Experience Report (`CrUX`) & Core Web Vitals Field Methodology | `web.dev` & `developer.chrome.com` Official Performance Methodology Docs | `https://web.dev/articles/inp` · `https://web.dev/articles/optimize-lcp` · `https://developer.chrome.com/docs/crux` |
| `W7-P10` | Apple (WebKit), Google (Blink/V8), Mozilla (Gecko/SpiderMonkey), Microsoft (Edge) | `2024` (updated `3.1` `2025–2026`) | BrowserBench Speedometer 3.0 Cross-Engine Responsiveness Methodology | BrowserBench Joint Engineering Release | `https://browserbench.org/Speedometer3.0/` |
| `W7-P11` | W3C GPU for the Web Working Group | `2024–2026` | W3C WebGPU & WebGPU Shading Language (`WGSL`) Specifications | W3C Technical Reports (`webgpu`, `WGSL`) | `https://www.w3.org/TR/webgpu/` · `https://www.w3.org/TR/WGSL/` |
| `W7-P12` | Liang Gong & Glenn Conner (Meta Engineering) | `2022` (framework active `v2.0.7`) | Meta Engineering `MemLab`: Three-Snapshot E2E JS Memory Leak Detection | Meta Engineering Technical Publication | `https://engineering.fb.com/2022/09/12/open-source/memlab/` |
| `W8-P01` | Yepang Liu, Chang Xu, Shing-Chi Cheung | `2014` | Characterizing and Detecting Performance Bugs for Smartphone Applications | Proceedings of the 36th International Conference on Software Engineering (`ICSE 2014`) | `https://doi.org/10.1145/2568225.2568229` *(Crossref-verified `2026-12-09`)* |
| `W8-P02` | Andreas Biørn-Hansen, Tor-Morten Grønli, Gheorghita Ghinea | `2019` | A Survey and Taxonomy of Core Concepts and Research Challenges in Cross-Platform Mobile Development | ACM Computing Surveys (`CSUR`), Vol. 51, No. 5 | `https://doi.org/10.1145/3241739` *(Crossref-verified `2026-12-09`)* |
| `W8-P03` | Andreas Biørn-Hansen, Christoph Rieger, Tor-Morten Grønli, Tim A. Majchrzak, Gheorghita Ghinea | `2020` | An Empirical Investigation of Performance Overhead in Cross-Platform Mobile Development Frameworks | Empirical Software Engineering (`EMSE`, Springer) | `https://doi.org/10.1007/s10664-020-09827-6` *(Crossref-verified `2026-12-09`)* |
| `W8-P04` | Linjie Pan, Baoquan Cui, Hao Liu, Jiwei Yan, Siqi Wang, Jun Yan, Jian Zhang | `2020` | Static Asynchronous Component Misuse Detection for Android Applications (`AsyncChecker`) | Proceedings of the 28th ACM Joint Meeting on ESEC/FSE (`ESEC/FSE 2020`) | `https://doi.org/10.1145/3368089.3409699` *(Crossref-verified `2026-12-09`)* |
| `W8-P05` | Mingsong Lv, Tao Hu, Menglong Cui, Tao Yang, Yiyang Zhou, Qingxu Deng, Nan Guan | `2025` | Improving UI Responsiveness in Android by Restructured Rendering | Journal of Systems Architecture (`JSA`, Elsevier, 2025) | `https://doi.org/10.1016/j.sysarc.2025.103580` *(Crossref-verified `2026-12-09`)* |
| `W8-P06` | Mark Claypool, Kajal Claypool, Feissal Damaa | `2006` | The Effects of Frame Rate and Resolution on Users Playing First Person Shooter Games | Proceedings of SPIE 6071, Multimedia Computing and Networking (`MMCN 2006`, Best Paper) | `https://doi.org/10.1117/12.648609` *(Crossref-verified `2026-12-09`)* |
| `W8-P07` | Josef Spjut, Ben Boudaoud, Kamran Binaee, Jonghyun Kim, Alexander Majercik, Morgan McGuire, David Luebke, Joohwan Kim | `2019` | Latency of 30 ms Benefits First Person Targeting Tasks More Than Refresh Rate Above 60 Hz | ACM `SIGGRAPH Asia 2019` Technical Briefs | `https://doi.org/10.1145/3355088.3365170` *(Crossref-verified `2026-12-09`)* |
| `W8-P08` | Shengmei Liu, Mark Claypool, Atsuo Kuwahara, Jamie Sherman, James J. Scovell | `2021` | Lower is Better? The Effects of Local Latencies on Competitive First-Person Shooter Game Players | Proceedings of the 2021 ACM CHI Conference on Human Factors in Computing Systems (`CHI 2021`) | `https://doi.org/10.1145/3411764.3445245` *(Crossref-verified `2026-12-09`)* |
| `W8-P09` | Auejin Ham, Junsu Lim, Sunjun Kim | `2021` | Do We Need a Faster Mouse? Empirical Evaluation of Asynchronicity-Induced Jitter | The 34th Annual ACM Symposium on User Interface Software and Technology (`UIST 2021`) | `https://doi.org/10.1145/3472749.3474783` *(Crossref-verified `2026-12-09`)* |
| `W8-P10` | Apple Inc. | `2020–2026` | Apple Performance Documentation: Understanding Hitches, MetricKit, XCTMetric & Audio Workgroups | Apple Developer Documentation (Technical Reference) | `https://developer.apple.com/documentation/xcode/understanding-hitches-in-your-app` · `https://developer.apple.com/documentation/metrickit` · `https://developer.apple.com/documentation/os/os_proc_available_memory` · `https://developer.apple.com/documentation/audiotoolbox/workgroup_management/understanding_audio_workgroups` *(HTTP 200 verified `2026-12-09`)* |
| `W8-P11` | Google Android Team | `2023–2026` | Google Android Developers: Android Vitals, App Startup, Jetpack Macrobenchmark & Baseline Profiles | Official Android Developers Technical Specifications | `https://developer.android.com/google/play/vitals` · `https://developer.android.com/topic/performance/issues/launch-time` · `https://developer.android.com/topic/performance/benchmarking/macrobenchmark-overview` · `https://developer.android.com/topic/performance/baselineprofiles/overview` *(HTTP 200 verified `2026-12-09`)* |
| `W8-P12` | Khronos Group (Vulkan Working Group) | `2022–2026` | Reducing Draw-Time Hitching with `VK_EXT_graphics_pipeline_library` | Khronos Vulkan Specification & Official Engineering Technical Post | `https://www.khronos.org/blog/reducing-draw-time-hitching-with-vk-ext-graphics-pipeline-library` *(HTTP 200 verified `2026-12-09`)* |
| `W8-P13` | Ross Bencina (`2011`); Nelson Lago & Fabio Kon (`2004`) | `2004 / 2011` | Real-Time Audio Programming 101: Time Waits for Nothing & The Quest for Low Latency | Canonical Industry Technical Reference (`rossbencina.com`) & Proceedings of the 30th International Computer Music Conference (`ICMC 2004`) | `http://www.rossbencina.com/code/real-time-audio-programming-101-time-waits-for-nothing` *(HTTP 200 verified `2026-12-09`)*; Lago & Kon (`ICMC 2004`, *"The Quest for Low Latency"*, IME-USP, `https://www.semanticscholar.org/paper/The-Quest-for-Low-Latency-Lago-Kon/37943d70659a35e4d2a13f0a3597b474e2d36d29`; no Crossref DOI minted for ICMC 2004 proceedings) |
| `W8-P14` | Chris Apple, David Trevelyan & LLVM Project Contributors | `2024–2026` | LLVM / Clang RealtimeSanitizer (`RTSan`) & Function Effect Analysis | Official LLVM Clang Compiler Documentation (Clang 20–23) & Audio Developer Conference (`ADC 2024`) | `https://clang.llvm.org/docs/RealtimeSanitizer.html` · `https://releases.llvm.org/20.1.0/tools/clang/docs/RealtimeSanitizer.html` *(HTTP 200 verified `2026-12-09`)* |
| `W9-P01` *(aliases: `W2-P10`)* | Manos Athanassoulis, Michael S. Kester, Lukas M. Maas, Radu Stoica, Stratos Idreos, Anastasia Ailamaki & Mark Callaghan | `2016` | The RUM Conjecture | 19th International Conference on Extending Database Technology (EDBT 2016) | `https://doi.org/10.5441/002/edbt.2016.42` *(Tier-2 absorbed from `SOTA §2.2.3 L609`, `GLOSS §6.1 L712`)* |
| `W9-P02` | Brian F. Cooper, Adam Silberstein, Erwin Tam, Raghu Ramakrishnan & Russell Sears | `2010` | YCSB: Benchmarking Cloud Serving Systems | 1st ACM Symposium on Cloud Computing (SoCC '10) | `https://doi.org/10.1145/1807128.1807152` *(Tier-1 verified `2026-12-09`)* |
| `W9-P03` | Djellel Eddine Difallah, Andrew Pavlo, Carlo Curino & Philippe Cudré-Mauroux | `2013` | OLTP-Bench (BenchBase): Extensible Relational DB Testbed | Proceedings of the VLDB Endowment (PVLDB), Vol. 7, No. 4 | `https://doi.org/10.14778/2732240.2732246` *(Crossref-verified `2026-12-09`)* |
| `W9-P04` | Transaction Processing Performance Council (TPC) | `2026` *(active specifications verified `2026-12-09`)* | TPC-C (`v5.11.0`), TPC-H (`v3.0.1`) & TPC-DS (`v4.0.0`) Standards | TPC Official Standards (`tpc.org`) | `https://www.tpc.org/tpc_documents_current_versions/current_specifications5.asp` *(Tier-1 verified `2026-12-09`)* |
| `W9-P05` | Diego Ongaro & John Ousterhout | `2014` | Raft: In Search of an Understandable Consensus Algorithm | USENIX Annual Technical Conference (USENIX ATC '14) | `https://www.usenix.org/conference/atc14/technical-sessions/presentation/ongaro` *(Tier-1 verified `2026-12-09`)* |
| `W9-P06` | Patrick O'Neil, Edward Cheng, Dieter Gawlick & Elizabeth O'Neil (`1996`); Siying Dong, Andrew Kryczka, Yanqin Jin & Michael Stumm (`2021`) | `1996` / `2021` | The LSM-Tree (1996) & RocksDB Production Evolution (2021) | *Acta Informatica* 33(4), pp. 351–385 (`1996`) · USENIX FAST '21 / *ACM Transactions on Storage* (`2021`) | `https://doi.org/10.1007/s002360050048` (`1996`) · `https://doi.org/10.1145/3483840` (`2021`) *(Both Tier-1 verified `2026-12-09`)* |
| `W9-P07` | Yu Gan, Yanqi Zhang, Dailun Cheng, Ankitha Shetty, Priyal Rathi, Nayan Katarki, Ariana Bruno, Justin Hu, Brian Ritchken, Brendon Jackson, Kelvin Hu, Meghna Pancholi, Yuan He, Brett Clancy, Chris Colen, Fukang Wen, Catherine Leung, Siyuan Wang, Leon Zaruvinsky, Mateo Espinosa, Rick Lin, Zhongling Liu, Jake Padilla & Christina Delimitrou | `2019` | DeathStarBench: Microservices & Hardware-Software Implications | 24th ACM International Conference on Architectural Support for Programming Languages and Operating Systems (ASPLOS '19) | `https://doi.org/10.1145/3297858.3304013` *(Tier-1 DOI verified `2026-12-09`; repo `SOTA §2.4.1b L822`)* |
| `W9-P08` | Xiangfeng Zhu, Guozhen She, Bowen Xue, Yu Zhang, Yongsu Zhang, Xuan Kelvin Zou, XiongChun Duan, Peng He, Arvind Krishnamurthy, Matthew Lentz, Danyang Zhuo & Ratul Mahajan | `2023` | Dissecting Overheads of Service Mesh Sidecars (`MeshInsight`) | ACM Symposium on Cloud Computing (SoCC '23) | `https://doi.org/10.1145/3620678.3624652` *(Tier-1 verified `2026-12-09`)* |
| `W9-P09` | Jay Kreps, Neha Narkhede & Jun Rao (`2011`); Paris Carbone, Asterios Katsifodimos, Stephan Ewen, Volker Markl, Seif Haridi & Kostas Tzoumas (`2015`) | `2011` / `2015` | Kafka (2011) & Apache Flink Unified Stream/Batch Engine (2015) | 6th International Workshop on Networking Meets Databases (NetDB '11) · *Bulletin of the IEEE Computer Society Technical Committee on Data Engineering*, 38(4), pp. 28–38 (`2015`) | `https://notes.stephenholiday.com/Kafka.pdf` *(NetDB '11)* · `http://sites.computer.org/debull/A15dec/p28.pdf` *(IEEE Data Eng. Bull. '15, Tier-1 verified `2026-12-09`)* |
| `W9-P11` | Rajesh Nishtala, Hans Fugal, Steven Grimm, Marc Kwiatkowski, Herman Lee, Harry C. Li, Ryan McElroy, Mike Paleczny, Daniel Peek, Paul Saab, David Stafford, Tony Tung & Venkateshwaran Venkataramani | `2013` | Scaling Memcache at Facebook (Leases, Fan-Out & Thundering Herd) | 10th USENIX Symposium on Networked Systems Design and Implementation (NSDI '13) | `https://www.usenix.org/conference/nsdi13/technical-sessions/presentation/nishtala` *(Tier-1 verified `2026-12-09`)* |
| `W9-P12` | Andrea Vattani, Flavio Chierichetti & Keegan Lowenstein | `2015` | Optimal Probabilistic Cache Stampede Prevention (`XFetch`) | Proceedings of the VLDB Endowment (PVLDB), Vol. 8, No. 8, pp. 886–897 | `https://doi.org/10.14778/2757807.2757813` *(Tier-1 verified `2026-12-09`)* |
| `W9-P13` | Jingyu Zhou, Meng Xu, Alexander Shraer, Bala Namasivayam, Alex Miller, Evan Tschannen, Steve Atherton, Andrew J. Beamon, Rusty Sears, John Leach, Dave Rosenthal, Xin Dong, Will Wilson, Ben Collins, David Scherer, Alec Grieser, Young Liu, Alvin Moore, Bhaskar Muppana, Xiaoge Su & Vishesh Yadav | `2021` | FoundationDB: Unbundled Transactional KV & Deterministic Simulation | ACM SIGMOD International Conference on Management of Data (SIGMOD '21) | `https://doi.org/10.1145/3448016.3457559` *(Tier-1 verified `2026-12-09`)* |
| `W9-P14` | Mohammad Shahrad, Rodrigo Fonseca, Íñigo Goiri, Gohar Chaudhry, Paul Batum, Jason Cooke, Eduardo Laureano, Colby Tresness, Mark Russinovich & Ricardo Bianchini (`2020`); Marc Brooker, Mike Danilov, Chris Greenwood & Phil Piwonka (`2023`) | `2020` / `2023` | Serverless Cold Starts & On-Demand Container Loading (`ATC '20` & `ATC '23`) | USENIX ATC '20 · USENIX ATC '23 | `https://doi.org/10.48550/arXiv.2003.03423` (`2020`) · `https://doi.org/10.48550/arXiv.2305.13162` (`2023`) *(Both Tier-1 verified `2026-12-09`)* |
| `W10-P01` | Gyeong-In Yu, Joo Seong Jeong, Geon-Woo Kim, Soojeong Kim, Byung-Gon Chun | `2022` | Orca: Iteration-Level Scheduling (Continuous Batching) | USENIX OSDI '22 (16th Symposium on Operating Systems Design and Implementation) | `https://www.usenix.org/conference/osdi22/presentation/yu` |
| `W10-P02` | Woosuk Kwon, Zhuohan Li, Siyuan Zhuang, Ying Sheng, Lianmin Zheng, Cody Hao Yu, Joseph E. Gonzalez, Hao Zhang, Ion Stoica | `2023` | vLLM / PagedAttention | ACM SOSP '23 (29th Symposium on Operating Systems Principles) | `https://doi.org/10.1145/3600006.3613165` \| `https://arxiv.org/abs/2309.06180` |
| `W10-P03` | Lianmin Zheng, Liangsheng Yin, Zhiqiang Xie, Chuyue Sun, Jeff Huang, Cody Hao Yu, Shiyi Cao, Christos Kozyrakis, Ion Stoica, Joseph E. Gonzalez, Clark Barrett, Ying Sheng | `2024` | SGLang / RadixAttention | NeurIPS 2024 (38th Conference on Neural Information Processing Systems) | `https://arxiv.org/abs/2312.07104` |
| `W10-P04` | Yinmin Zhong, Shengyu Liu, Junda Chen, Jianbo Hu, Yibo Zhu, Xuanzhe Liu, Xin Jin, Hao Zhang | `2024` | DistServe: Disaggregating Prefill and Decoding for Goodput-Optimized Serving | USENIX OSDI '24 | `https://arxiv.org/abs/2401.09670` |
| `W10-P05` | Amey Agrawal, Nitin Kedia, Ashish Panwar, Jayashree Mohan, Nipun Kwatra, Bhargav S. Gulavani, Alexey Tumanov, Ramachandran Ramjee | `2024` | Sarathi-Serve: Chunked Prefills & Stall-Free Batching | USENIX OSDI '24 | `https://arxiv.org/abs/2403.02310` |
| `W10-P06` | Yaniv Leviathan, Matan Kalman, Yossi Matias | `2023` | Speculative Decoding (and Feature-Level / Multi-Head Extensions) | ICML 2023 (with companion feature/head extensions: Medusa, Cai et al. ICML 2024 `arXiv:2401.10774`; EAGLE, Li et al. ICML 2024 `arXiv:2401.15077`) | `https://arxiv.org/abs/2211.17192` |
| `W10-P07` | Jay Shah, Ganesh Bikshandi, Ying Zhang, Vijay Thakkar, Pradeep Ramani, Tri Dao | `2024` | FlashAttention-3 & Architectural KV-Cache Compression (MQA, GQA, MLA) | NeurIPS 2024 (with KV-cache companions: MQA, Shazeer 2019 `arXiv:1911.02150`; GQA, Ainslie et al. EMNLP 2023 `arXiv:2305.13245`; DeepSeek-V2 MLA, DeepSeek-AI 2024 `arXiv:2405.04434`) | `https://arxiv.org/abs/2407.08608` |
| `W10-P08` | Elias Frantar et al. (`GPTQ`); Guangxuan Xiao et al. (`SmoothQuant`); Ji Lin et al. (`AWQ`) | `2023–2024` | LLM Post-Training Quantization Foundations (GPTQ, SmoothQuant, AWQ) | ICLR 2023 (`GPTQ`); ICML 2023 (`SmoothQuant`); MLSys 2024 Best Paper (`AWQ`) | `https://arxiv.org/abs/2210.17323` (`GPTQ`) · `https://arxiv.org/abs/2211.10438` (`SmoothQuant`) · `https://arxiv.org/abs/2306.00978` (`AWQ`) |
| `W10-P09` | Vijay Janapa Reddi et al. (Inference); Peter Mattson et al. (Training); MLCommons | `2020–2025` | MLPerf Inference & Training Benchmarks (incl. v5.0 / v5.1 LLM Rules) | ACM/IEEE ISCA 2020 (`Inference`); MLSys 2020 (`Training`); MLCommons Inference `v5.0`/`v5.1` (`2025`) | `https://doi.org/10.1109/ISCA45697.2020.00045` (`arXiv:1911.02549`) · `https://arxiv.org/abs/1910.01500` |
| `W10-P10` | Aakanksha Chowdhery et al. (`PaLM`); Deepak Narayanan, Mohammad Shoeybi et al. (`Megatron-LM`) | `2021–2022` | PaLM (`MFU`/`HFU`) & Megatron-LM Exact Transformer FLOPs | JMLR / arXiv (`PaLM`); ACM/IEEE SC '21 (`Megatron-LM`) | `https://arxiv.org/abs/2204.02311` (`PaLM`) · `https://arxiv.org/abs/2104.04473` (`Megatron-LM`) |
| `W10-P11` | Samyam Rajbhandari et al. (`ZeRO`); Yanli Zhao et al. (`FSDP`); Jason Ansel, Edward Z. Yang, Horace He et al. (`PyTorch 2`) | `2020–2024` | ZeRO, PyTorch FSDP & PyTorch 2 (`torch.compile`) | SC '20 (`ZeRO`); PVLDB 2023 (`FSDP`); ACM ASPLOS '24 (`PyTorch 2`) | `https://arxiv.org/abs/1910.02054` (`ZeRO`) · `https://arxiv.org/abs/2304.11277` (`FSDP`) · `https://doi.org/10.1145/3620665.3640366` (`PyTorch 2`) |
| `W10-P12` | Yury A. Malkov & Dmitry A. Yashunin (`HNSW`); Hervé Jégou, Matthijs Douze & Cordelia Schmid (`IVF-PQ`); Matthijs Douze et al. (`Faiss`) | `2011–2024` | HNSW, IVF-PQ & The Faiss Library | IEEE TPAMI 2020 (`HNSW`); IEEE TPAMI 2011 (`IVF-PQ`); arXiv 2024 (`Faiss`) | `https://doi.org/10.1109/TPAMI.2018.2889473` (`HNSW`) · `https://doi.org/10.1109/TPAMI.2010.57` (`IVF-PQ`) · `https://arxiv.org/abs/2401.08281` (`Faiss`) |
| `W10-P13` | Suhas Jayaram Subramanya et al. (`DiskANN`); Siddharth Gollapudi et al. (`Filtered-DiskANN`); Liana Patel, Peter Kraft, Carlos Guestrin & Matei Zaharia (`ACORN`) | `2019–2024` | DiskANN, Filtered-DiskANN & ACORN | NeurIPS 2019 (`DiskANN`); ACM WWW '23 (`Filtered-DiskANN`); ACM SIGMOD '24 (`ACORN`) | `https://proceedings.neurips.cc/paper/2019/hash/09853c7fb1d3f9e67bc9afef8b3b437f-Abstract.html` · `https://doi.org/10.1145/3543507.3583552` · `https://doi.org/10.1145/3654923` (`arXiv:2403.04871`) |
| `W10-P14` | Martin Aumüller, Erik Bernhardsson & Alexander Faithfull (`ANN-Benchmarks`); Harsha Vardhan Simhadri et al. (`Big-ANN`) | `2020–2024` | ANN-Benchmarks & NeurIPS Big-ANN Competitions | Information Systems (2020); NeurIPS '21 & NeurIPS '23 Competitions | `https://doi.org/10.1016/j.is.2019.02.006` · `https://arxiv.org/abs/2205.03763` · `https://arxiv.org/abs/2409.17424` |
| `W10-P15` | Nandan Thakur et al. (`BEIR`); Niklas Muennighoff et al. (`MTEB`); Shahul Es et al. (`RAGAS`); Bin Gao et al. (`CachedAttention`); Fu Bang (`GPTCache`) | `2021–2024` | RAG Retrieval, Evaluation & Caching Benchmarks (BEIR, MTEB, RAGAS, CachedAttention, GPTCache) | NeurIPS '21 (`BEIR`); EACL '23 (`MTEB`); EACL '24 (`RAGAS`); USENIX ATC '24 (`CachedAttention`); NLP-OSS '23 (`GPTCache`) | `https://arxiv.org/abs/2104.08663` (`BEIR`) · `https://arxiv.org/abs/2210.07316` (`MTEB`) · `https://arxiv.org/abs/2309.15217` (`RAGAS`) · `https://arxiv.org/abs/2403.19708` (`CachedAttention`) · `https://aclanthology.org/2023.nlposs-1.24/` (`GPTCache`) |
| `W10-P16` | Shypula et al. (`PIE`), Huang et al. (`EffiBench`/`EffiBench-X`), Ouyang et al. (`KernelBench`), `robust-kbench`, `KernelBench-Verified`, `GSO`, `AlgoTune`, `SWE-Perf`, `SWE-fficiency`, `FormulaCode`, `PerfCodeBench`, `PeepholeBench`, `Rethinking Code Perf` | `2024–2026` | Agentic Code-Optimization Benchmarks Corpus (`PIE` through `Rethinking Code Perf`) | ICLR 2024, NeurIPS 2024/2025, ICML 2025/2026, arXiv 2025–2026 *(full verified index in `2026-12-04 SOTA §2.5.4 L930–L954` & `GLOSS §6.1 #140–#158`)* | `arXiv:2302.07867` (`PIE`) · `arXiv:2502.10517` (`KernelBench`) · `arXiv:2509.14279` (`robust-kbench`) · `arXiv:2607.16241` (`KernelBench-Verified`) · `arXiv:2505.23671` (`GSO`) · `arXiv:2507.12415` (`SWE-Perf`) · `arXiv:2511.06090` (`SWE-fficiency`) · `arXiv:2603.16011` (`FormulaCode`) · `arXiv:2605.15222` (`PerfCodeBench`) · `arXiv:2607.07619` (`Rethinking Code Perf`) *(all Tier-2 verified in `2026-12-04 v2`)* |
| `W10-P17` | `PerfAgent` Authors; `SkillsBench` Authors; Microsoft Research (`PerfBench`); `PERFOPT-Bench` Authors; Google (`ECO`) | `2025–2026` | Autonomous Performance Engineering Loops & Production Deployment (`PerfAgent`, `SkillsBench v4`, `PerfBench`, `PERFOPT-Bench`, Google `ECO`) | AGENT 2026 (`PerfBench`), USENIX OSDI 2026 (`ECO`), arXiv 2025–2026 *(absorbed from `2026-12-04 SOTA §2.5.4 L943–L954` & `GLOSS §6.1 #150,#154,#159,#160`)* | `arXiv:2509.24091` (`PerfBench`) · `arXiv:2602.12670` (`SkillsBench v4`) · `arXiv:2607.07744` (`PERFOPT-Bench`) · `arXiv:2607.19653` (`PerfAgent`) · Google `ECO` (USENIX OSDI 2026) |
| `W10-P18` | METR (Model Evaluation & Threat Research); Goodfetch `llm-eval` Spec 11 & Blind-Review Remediation | `2025–2026` | METR Frontier Reward-Hacking Advisory & Anti-Bias Eval Primitives (`llm-eval`) | METR Research Post (`2025-06-05`, absorbed from `2026-12-04 SOTA §2.5.4 L928`); local engineering wiki (`wiki/llm-eval/spec11-anti-bias-and-testing-2026-12-05.md`, `blind-review-remediation-2026-12-06.md`) | `https://metr.org/blog/2025-06-05-recent-reward-hacking/` *(Tier-1 verified `2026-12-09`)* · local `wiki/llm-eval/` |
| `W11-P01` | Mark Horowitz, Thomas Indermaur & Ricardo Gonzalez | `1994` | Low-Power Digital Design (`EDP` Priority — Non-Regression Invariant) | Proceedings of the 1994 IEEE Symposium on Low Power Electronics (`LPE '94`) | `https://doi.org/10.1109/LPE.1994.573184` *(live-verified via Crossref on `2026-12-09`; `2026-12-04 SOTA §2.3.1 L647`, `BASELINE §4.1`)* |
| `W11-P02` | Ricardo Gonzalez & Mark Horowitz | `1996` | Energy Dissipation in General Purpose Microprocessors | IEEE Journal of Solid-State Circuits (`JSSC`), Vol. 31, No. 9, pp. 1277–1284 | `https://doi.org/10.1109/4.535411` *(live-verified via Crossref on `2026-12-09`; `2026-12-04 GLOSS L744`)* |
| `W11-P03` | Alain J. Martin | `2001` | Towards an Energy Complexity of Computation (`Et²` / `ED²P`) | Information Processing Letters, Vol. 77, Issues 2–4, pp. 181–187 | `https://doi.org/10.1016/S0020-0190(00)00214-3` *(live-verified via Crossref on `2026-12-09`)* |
| `W11-P04` | Moritz Lipp, Andreas Kogler, David Oswald, Michael Schwarz, Catherine Easdon, Claudio Canella & Daniel Gruss | `2021` | PLATYPUS: Software-Based Power Side-Channel Attacks on x86 | 2021 IEEE Symposium on Security and Privacy (`IEEE S&P 2021`) | `https://doi.org/10.1109/SP40001.2021.00063` *(live-verified via Crossref on `2026-12-09`; `2026-12-04 SOTA §2.3.6 #4 L764`)* |
| `W11-P05` | Guillaume Raffin & Denis Trystram *(companion: Kashif Nizam Khan, Mikael Hirki, Tapio Niemi & Jukka K. Nurminen, 2018)* | `2025` *(early access `2024`)* | Dissecting the Software-Based Measurement of CPU Energy Consumption (`RAPL` Accuracy) | IEEE Transactions on Parallel and Distributed Systems (`TPDS`), Vol. 36, Issue 1, pp. 96–107 *(companion: ACM TOMPECS 2018, *RAPL in Action*)* | `https://doi.org/10.1109/TPDS.2024.3492336` & `https://doi.org/10.1145/3177754` *(both live-verified via Crossref on `2026-12-09`; `2026-12-04 SOTA §2.3.6 #4 L764`)* |
| `W11-P06` | June Sallou, Luís Cruz & Thomas Durieux | `2023` *(updated `2024`)* | EnergiBridge: Empowering Software Sustainability through Cross-Platform Energy Measurement | arXiv preprint (`cs.SE`) — companion paper to `tdurieux/EnergiBridge` | `https://arxiv.org/abs/2312.13897` *(verified via arXiv & `2026-12-04 SOTA §2.3.6 #4 L764`, `GLOSS L833`)* |
| `W11-P07` | Zeyu Yang, Karel Adámek & Wesley Armour | `2024` | Accurate and Convenient Energy Measurements for GPUs (NVIDIA Built-In Power Sensor Study) | SC24: International Conference for High Performance Computing, Networking, Storage and Analysis | `https://doi.org/10.1109/SC41406.2024.00028` · `https://arxiv.org/abs/2312.02741` *(live-verified via Crossref on `2026-12-09`)* |
| `W11-P08` | Green Software Foundation / ISO/IEC JTC 1 | `2024` | ISO/IEC 21031:2024 — Software Carbon Intensity (`SCI`) Specification | International Standard `ISO/IEC 21031:2024` | `https://sci.greensoftware.foundation/` *(HTTP 200 live-verified `2026-12-09`; `2026-12-04 SOTA §2.3.1 L647`, `GLOSS L536`)* |
| `W11-P09` | Udit Gupta, Young Geun Kim, Sylvia Lee, Jordan Tse, Hsien-Hsin S. Lee, Gu-Yeon Wei, David Brooks & Carole-Jean Wu *(companion `ACT`: Gupta, Elgamal, Hills, Wei, Lee, Brooks & Wu, 2022)* | `2021` & `2022` | Chasing Carbon & ACT: Architectural Embodied vs Operational Carbon | IEEE HPCA 2021 & ACM/IEEE ISCA 2022 | `https://doi.org/10.1109/HPCA51647.2021.00076` & `https://doi.org/10.1145/3470496.3527408` *(both live-verified via Crossref on `2026-12-09`)* |
| `W11-P10` | Standard Performance Evaluation Corporation (`SPEC`) & Energy Efficient HPC Working Group (`EE HPC WG` / `TOP500`) | `2008–2026` *(living standards)* | SPECpower_ssj2008 & Green500 (EE HPC WG Power Measurement Methodology) | SPEC Benchmark Specification & EE HPC WG Power Measurement Methodology (`Levels 1–3`) | `https://www.spec.org/power_ssj2008/` & `https://top500.org/lists/green500/` *(HTTP 200 live-verified `2026-12-09`)* |
| `W11-P11` *(aliases: `W12-P08`)* | Gang Ren, Eric Tune, Tipp Moseley, Yixin Shi, Silvius Rus & Robert Hundt | `2010` | Google-Wide Profiling (`GWP`): A Continuous Profiling Infrastructure for Data Centers | IEEE Micro, Vol. 30, Issue 4, pp. 65–79 | `https://doi.org/10.1109/MM.2010.68` *(live-verified via Crossref on `2026-12-09`)* |
| `W11-P12` | OpenTelemetry Profiling SIG / GNU Binutils (`SFrame`) / Linux Kernel Maintainers | `2025–2026` | OpenTelemetry Profiling Signal (`OTLP v1.10+`, `OTEP 4719` Process Resource Attrs) & Linux `6.17–6.19` Deferred FP User Unwind / GNU `SFrame` Spec | OpenTelemetry Spec (`Public Alpha`, `OTEP 4719` mmap resource attrs — not per-request `trace_id`), GNU Binutils `SFrame` Spec (in-kernel parser unmerged upstream through `v7.4-rc6`), Linux `6.17–6.19` (`UNWIND_USER_TYPE_FP`); `OTel eBPF Profiler` uses `.eh_frame` | `https://sourceware.org/binutils/docs/sframe-spec.html` & `https://github.com/open-telemetry/opentelemetry-ebpf-profiler` *(live-verified `2026-12-09`; `2026-12-04 SOTA §2.3.6 #9 L769`)* |
| `W11-P13` | Betsy Beyer, Niall Richard Murphy, David K. Rensin, Kent Kawahara & Stephen Thorne (Google) | `2018` | The Site Reliability Workbook (Chapter 5: Alerting on SLOs) | O'Reilly Media / Google SRE Books (`sre.google`) | `https://sre.google/workbook/alerting-on-slos/` *(HTTP 200 live-verified `2026-12-09`)* |
| `W11-P14` | Benjamin H. Sigelman et al. (Google, `2010`); Jonathan Kaldor et al. (Facebook, `2017`); Pedro H. B. Las-Casas, Giorgi Papakerashvili, Vaastav Anand & Jonathan Mace (`2019`) | `2010–2019` | Dapper, Canopy & Sifter: Distributed Tracing Overhead & Tail-Based Sampling | Google Tech Report `dapper-2010-1`; ACM SOSP '17 (`Canopy`); ACM SoCC '19 (`Sifter`) | `https://research.google/pubs/dapper-a-large-scale-distributed-systems-tracing-infrastructure/` · `https://doi.org/10.1145/3132747.3132749` · `https://doi.org/10.1145/3357223.3362736` *(DOIs live-verified via Crossref on `2026-12-09`)* |
| `W11-P15` | Michael Lindon, Chris Sanden & Vaché Shirikian (Netflix) | `2022` | Rapid Regression Detection in Software Deployments through Sequential Testing (Post-`Kayenta` Canary) | Proceedings of the 28th ACM SIGKDD Conference on Knowledge Discovery and Data Mining (`KDD '22`) | `https://doi.org/10.1145/3534678.3539099` *(live-verified via Crossref on `2026-12-09`; `2026-12-04 SOTA §2.3.6 #10 L770`)* |
| `W11-P16` | FinOps Foundation (Linux Foundation) | 2025–2026 | FinOps Open Cost & Usage Specification (`FOCUS 1.3` / `1.4`) | FinOps Open Standard Specification *(Shahrad et al. USENIX ATC '20 split to canonical `W9-P14`)* | https://focus.finops.org/ |
| `W11-P17` | Guillaume Fieni, Romain Rouvoy & Lionel Seinturier (`SmartWatts`, `2020`); Marcelo Amaral, Huamin Chen, Tatsuhiro Chiba, Rina Nakazawa, Sunyanan Choochotkaew, Eun Kyung Lee & Tamar Eilam (`Kepler`, `2023`) | `2020` & `2023` | SmartWatts & Kepler: Software-Defined Container Energy Attribution | 20th IEEE/ACM CCGrid 2020 (`SmartWatts`) & 16th IEEE CLOUD 2023 (`Kepler`) | `https://doi.org/10.1109/CCGrid49817.2020.00-45` & `https://doi.org/10.1109/CLOUD60044.2023.00017` *(both live-verified via Crossref on `2026-12-09`; `2026-12-04 SOTA §2.3.6 #4 L764`)* |
| `W12-P01` | David Daly, William Brown, Henrik Ingo, Jim O'Leary, David Bradford | `2020` | Change-Point Detection for CI Performance Regressions at MongoDB | Proceedings of ACM/SPEC ICPE 2020 (arXiv: `2003.00584`) | `https://doi.org/10.1145/3358960.3375791` \| `https://arxiv.org/abs/2003.00584` |
| `W12-P02` | David Daly | `2021` | Creating a Virtuous Cycle in Performance Testing at MongoDB | Proceedings of ACM/SPEC ICPE 2021 | `https://doi.org/10.1145/3427921.3450234` |
| `W12-P03` | Matt Fleming et al. (`2023`); Henrik Ingo (`2025`) | `2023` (updated `2025`) | Apache Otava (ex-Hunter): Change-Point Detection for Continuous Performance Engineering | ACM/SPEC ICPE 2023 & arXiv (`2025`) | `https://doi.org/10.1145/3578244.3583719` \| `https://arxiv.org/abs/2505.06758` |
| `W12-P04` | Christoph Laaber, Joel Scheuner, Philipp Leitner | `2019` | Software Microbenchmarking in the Cloud: How Bad Is It Really? | Empirical Software Engineering (EMSE), Vol. 24(4), pp. 2469–2508 | `https://doi.org/10.1007/s10664-019-09681-1` |
| `W12-P05` | Dirk Beyer, Stefan Löwe, Philipp Wendler | `2019` | Reliable Benchmarking: Requirements and Solutions (`BenchExec`) | International Journal on Software Tools for Technology Transfer (STTT), Vol. 21(1), pp. 1–29 | `https://doi.org/10.1007/s10009-017-0469-y` |
| `W12-P06` | Dong Young Yoon, Yang Wang, Miao Yu, Elvis Huang, Juan Ignacio Jones, Abhinay Kukkadapu, Osman Kocas, Jonathan Wiepert, Kapil Goenka, Sherry Chen, Yanjun Lin, Zhihui Huang, Jocelyn Kong, Michael Chow, Chunqiang Tang (Meta) | `2024` | FBDetect: Catching Tiny Performance Regressions at Hyperscale through In-Production Monitoring | ACM SIGOPS 30th Symposium on Operating Systems Principles (SOSP 2024) | `https://doi.org/10.1145/3694715.3695977` |
| `W12-P07` *(aliases: `W9-P10`)* | J. Lategan (CockroachDB) | `2026` | Multi-Tiered Performance Regression Detection at CockroachDB | ACM DBTest '26 | `https://doi.org/10.1145/3810991.3811636` |
| `W12-P09` | Tim Henderson, Sean Dorward, Eric Nickell, Collin Johnston, S. Kondareddy (Google) | `2023` | Flake Aware Culprit Finding (`FACF`) | IEEE Conference on Software Testing, Verification and Validation (ICST 2023 — Industry Track) | `https://doi.org/10.1109/ICST57152.2023.00041` |
| `W12-P10` | Atif M. Memon, Zebao Gao, Bao-Ngoc Nguyen, Sanjeev Dhanda, Eric Nickell, Rob Siemborski, John Micco (Google) | `2017` | Taming Google-Scale Continuous Testing (`TAP`) | IEEE/ACM ICSE-SEIP 2017 | `https://doi.org/10.1109/ICSE-SEIP.2017.16` |
| `W12-P11` | Mateusz Machalica, Alex Samylkin, Meredith Porth, Satish Chandra (Facebook / Meta) | `2019` | Predictive Test Selection at Meta | IEEE/ACM ICSE-SEIP 2019 | `https://arxiv.org/abs/1810.05286` |
| `W12-P12` | Sundaram Ananthanarayanan, Masoud Saeida Ardekani, et al. (Uber, 2019); Uber Engineering (2025) | `2019` / `2025` | Speculative Merge Queues at Scale (`SubmitQueue` & `CI at Scale`) | ACM EuroSys 2019 & arXiv (`2025`) | `https://doi.org/10.1145/3302424.3303970` \| `https://arxiv.org/abs/2501.03440` |
| `V2-GAP-P01` | IETF TLS Working Group (`RFC 10024`) | 2026 | Post-Quantum/Traditional Hybrid Key Agreement for TLS 1.3 (`X25519MLKEM768`) | IETF Proposed Standard (August 2026) | [https://www.rfc-editor.org/rfc/rfc10024.txt](https://www.rfc-editor.org/rfc/rfc10024.txt) |
| `V2-GAP-P02` | NIST | 2024 | Module-Lattice-Based Key-Encapsulation Mechanism Standard (`ML-KEM` / `FIPS 203`) | Federal Information Processing Standards Publication 203 | [https://doi.org/10.6028/NIST.FIPS.203](https://doi.org/10.6028/NIST.FIPS.203) |
| `V2-GAP-P03` | J. Iyengar & M. Thomson (Eds., IETF) | 2021 | QUIC: A UDP-Based Multiplexed and Secure Transport (`RFC 9000`) | IETF Proposed Standard (`RFC 9000 §8.1` Anti-Amplification) | [https://www.rfc-editor.org/rfc/rfc9000.html](https://www.rfc-editor.org/rfc/rfc9000.html) |

#### 4.1.2 Standalone `2026-12-04 §6.1` Carry-Forward Papers (`21` Entries — Zero Regression, `X3-29` Fixed)

- **`v2-#11`:** **Axboe, J.** (2019). *Efficient IO with io_uring*. [kernel.dk/io_uring.pdf](https://kernel.dk/io_uring.pdf) — *(`V03`)*
- **`v2-#21`:** **Chandler Carruth** (2015). *"Tuning C++: Benchmarks, and CPUs, and Compilers! Oh My!"*. CppCon 2015. — *(`V02`)*
- **`v2-#22`:** **Charith Mendis, Alex Renda, Saman Amarasinghe & Michael Carbin** (2019). *"Ithemal: Accurate, Portable and Fast Basic Block Throughput Estimation"*. ICML 2019. URL: [http://proceedings.mlr.press/v97/mendis19a.html](http://proceedings.mlr.press/v97/mendis19a.html) / [https://arxiv.org/abs/1808.07412](https://arxiv.org/abs/1808.07412) — *(`V02`)*
- **`v2-#38`:** **Frigo, M., Leiserson, C. E., Prokop, H., & Ramachandran, S.** (1999). *Cache-Oblivious Algorithms*. FOCS 1999, IEEE, pp. 285–297. DOI: [10.1109/SFFCS.1999.814600](https://doi.org/10.1109/SFFCS.1999.814600) | [IEEE Xplore](https://ieeexplore.ieee.org/document/814600) (revised ACM TALG 2012 edition: [10.1145/2071379.2071383](https://doi.org/10.1145/2071379.2071383)) — *(`V03`)*
- **`v2-#40`:** **Gabriele Paoloni** (2010). *"How to Benchmark Code Execution Times on Intel IA-32 and IA-64 Instruction Set Architectures"*. Intel White Paper, Document Number `324264-001`. — *(`V02`)*
- **`v2-#54`:** **Hu, X., Wang, X., Zhou, L., Luo, Y., Ding, C., & Wang, Z.** (2016). *Kinetic Modeling of Data Eviction in Cache*. USENIX ATC '16. [USENIX ATC '16](https://www.usenix.org/conference/atc16/technical-sessions/presentation/hu) — *(`V03`)*
- **`v2-#57`:** **Jan Wichelmann, Ahmad Moghimi, Thomas Eisenbarth & Berk Sunar** (2018). *"MicroWalk: A Framework for Finding Side Channels in Binaries"*. ACM ACSAC 2018. DOI: [https://doi.org/10.1145/3274694.3274741](https://doi.org/10.1145/3274694.3274741) — *(`V02`)*
- **`v2-#58`:** **Jiayi Wei, Jia Chen, Yu Feng, Kostas Ferles & Isil Dillig** (2018). *"Singularity: Pattern Fuzzing for Worst Case Complexity"*. ACM ESEC/FSE 2018. DOI: [https://doi.org/10.1145/3236024.3236039](https://doi.org/10.1145/3236024.3236039) — *(`V02`)*
- **`v2-#74`:** **Liétar, P., Butler, T., Clebsch, S., Drossopoulou, S., Franco, J., Parkinson, M. J., Shamis, A., Wintersteiger, C. M., & Chisnall, D.** (2019). *snmalloc: A Message Passing Allocator*. ISMM 2019, ACM. DOI: [10.1145/3315573.3329980](https://doi.org/10.1145/3315573.3329980) | [ACM DL](https://dl.acm.org/doi/10.1145/3315573.3329980) — *(`V03`)*
- **`v2-#83`:** **Megiddo, N., & Modha, D. S.** (2003). *ARC: A Self-Tuning, Low Overhead Replacement Cache*. USENIX FAST '03. [USENIX FAST '03](https://www.usenix.org/conference/fast-03/arc-self-tuning-low-overhead-replacement-cache) — *(`V03`)*
- **`v2-#89`:** **Robert O'Callahan et al.** (2017). *"Engineering Record and Replay for Deployability"* (`rr`). USENIX ATC 2017. Official site: [https://rr-project.org](https://rr-project.org) — *(`V02`)*
- **`v2-#92`:** **Scott A. Crosby & Dan S. Wallach** (2003). *"Denial of Service via Algorithmic Complexity Attacks"*. USENIX Security Symposium 2003. — *(`V02`)*
- **`v2-#104`:** **William Blair et al.** (2020). *"HotFuzz: Discovering Algorithmic Denial-of-Service Vulnerabilities Through Guided Micro-Fuzzing"*. NDSS 2020. DOI: [https://doi.org/10.14722/ndss.2020.24415](https://doi.org/10.14722/ndss.2020.24415) — *(`V02`)*
- **`v2-#105`:** **Wires, J., Ingram, S., Drudi, Z., Harvey, N. J. A., & Warfield, A.** (2014). *Characterizing Storage Workloads with Counter Stacks*. USENIX OSDI '14. [USENIX OSDI '14](https://www.usenix.org/conference/osdi14/technical-sessions/presentation/wires) — *(`V03`)*
- **`v2-#141`:** **Huang, D., et al.** (2024). *EffiBench: Benchmarking the Efficiency of Automatically Generated Code*. NeurIPS 2024. arXiv: [arXiv:2402.02037](https://arxiv.org/abs/2402.02037) — *(`v2` `11`, `tri-03`)*
- **`v2-#142`:** **EffiBench-X Authors** (2025). *EffiBench-X: A Multi-Language Benchmark for Measuring Efficiency of LLM-Generated Code (6 Languages)*. NeurIPS 2025. arXiv: [arXiv:2505.13004](https://arxiv.org/abs/2505.13004) — *(`v2` `11`, `tri-03`)*
- **`v2-#143`:** **PerfCodeGen Authors** (2024). *PerfCodeGen: Improving Performance of LLM Generated Code with Execution Feedback*. arXiv: [arXiv:2412.03578](https://arxiv.org/abs/2412.03578) — *(`v2` `11`, `tri-03`)*
- **`v2-#148`:** **AlphaEvolve / Google DeepMind** (2025). *AlphaEvolve: A Coding Agent for Scientific and Algorithmic Discovery*. arXiv: [arXiv:2506.13131](https://arxiv.org/abs/2506.13131) — *(`v2` `11`, `tri-03`)*
- **`v2-#151`:** **SysMoBench Authors** (2025). *SysMoBench: Formal TLA+ Systems Modeling Benchmark*. ICLR. arXiv: [arXiv:2509.23130](https://arxiv.org/abs/2509.23130) — *(`v2` `11`, `tri-03`)*
- **`v2-#153`:** **ARTEMIS Authors** (2025). *ARTEMIS: Evolutionary Optimization of Agent Configurations and Prompts*. arXiv: [arXiv:2512.09108](https://arxiv.org/abs/2512.09108) — *(`v2` `11`, `tri-03`)*
- **`v2-#157`:** **PeepholeBench Authors** (2026). *PeepholeBench: Evaluating LLM-Generated LLVM `InstCombine` Optimizations*. arXiv: [arXiv:2607.02684](https://arxiv.org/abs/2607.02684) — *(`v2` `tri-03`)*

#### 4.1.3 Cross-Model Verified Additions & Restored Baseline DOIs (`23` Entries — Run B + `X1`/`X2`/`X3`)

| ID | Authors / Body | Year | Title | Venue / Standard | Verified DOI / arXiv |
| :--- | :--- | :-: | :--- | :--- | :--- |
| `X1-P01` | Benjamin Weigell, Simon Hornung & Bernhard Bauer | 2026 | METRION: A Framework for Accurate Software Energy Measurement | Proceedings of the IEEE/ACM 10th International Workshop on Green and Sustainable Software (GREENS '26) | https://doi.org/10.1145/3786148.3788635 |
| `X2-P01` | Andreas Casparsen, Jonas Ellegaard Jakobsen, Jimmy Jessen Nielsen, Petar Popovski & Israel Leyva-Mayorga | 2026 | Statistical Characterization and Prediction of E2E Latency over LEO Satellite Networks | *npj Wireless Technology* (2026) | https://doi.org/10.1038/s44459-026-00044-z |
| `X2-P02` | Michael Lindon, Dae Woong Ham, Martin Tingley & Iavor Bojinov | 2022 | Anytime-Valid Linear Models and Regression Adjusted Causal Inference in Randomized Experiments | arXiv Preprint (`X2-D02` — distinct from Lindon et al. KDD 2022 `W11-P15`) | https://arxiv.org/abs/2210.08589 |
| `X2-P03` | EunYi Chung & Joseph P. Romano | 2013 | Exact and Asymptotically Robust Permutation Tests | *Annals of Statistics* / arXiv (`X2-D08` — studentized permutation weak-null validity) | https://arxiv.org/abs/1304.5939 |
| `X2-P04` | E. L. Kaplan & Paul Meier | 1958 | Nonparametric Estimation from Incomplete Observations | *Journal of the American Statistical Association*, 53(282), 457–481 | https://doi.org/10.1080/01621459.1958.10501452 |
| `X2-P05` | C. J. Clopper & E. S. Pearson | 1934 | The Use of Confidence or Fiducial Limits Illustrated in the Case of the Binomial | *Biometrika*, 26(4), 404–413 | https://doi.org/10.1093/biomet/26.4.404 |
| `X2-P06` | David G. Kendall | 1953 | Stochastic Processes Occurring in the Theory of Queues and Their Analysis by the Method of the Imbedded Markov Chain | *The Annals of Mathematical Statistics*, 24(3), 338–354 | https://doi.org/10.1214/aoms/1177728975 |
| `X2-P07` | Shaler Stidham, Jr. | 2002 | Analysis, Design, and Control of Queueing Systems | *Operations Research*, 50(1), 197–216 | https://doi.org/10.1287/opre.50.1.197.17783 |
| `X2-P08` | Christopher A. T. Ferro & Johan Segers | 2003 | Inference for Clusters of Extreme Values | *Journal of the Royal Statistical Society: Series B*, 65(2), 545–556 | https://doi.org/10.1111/1467-9868.00401 |
| `X2-P09` | Kaylea Haynes, Paul Fearnhead & Idris A. Eckley | 2016 | A Computationally Efficient Nonparametric Approach for Changepoint Detection (`NP-PELT`) | *Statistics and Computing*, 27, 1293–1305 | https://doi.org/10.1007/s11222-016-9687-5 |
| `X3-P01` | Robert I. Davis & Liliana Cucu-Grosjean | 2019 | A Survey of Probabilistic Timing Analysis Techniques for Real-Time Systems | *Leibniz Transactions on Embedded Systems* (`LITES`), 6(1), 03:1–03:60 | https://doi.org/10.4230/lites-v006-i001-a003 |
| `X3-P02` | Henrik Ingo & David Daly | 2020 | Automated System Performance Testing at MongoDB | ACM Workshop on Testing Database Systems (`DBTest '20`) | https://doi.org/10.1145/3395032.3395323 \| https://arxiv.org/abs/2004.08425 |
| `X3-P03` | Debendra Das Sharma, Robert Blankenship & Daniel S. Berger | 2024 | An Introduction to the Compute Express Link (CXL) Interconnect | *ACM Computing Surveys*, 56(11) | https://doi.org/10.1145/3669900 |
| `X3-P04` | Tongping Liu, Chen Tian, Ziang Hu & Emery D. Berger | 2014 | PREDATOR: Predictive False Sharing Detection *(Fixed Verified DOI)* | Proceedings of the 19th ACM SIGPLAN Symposium on Principles and Practice of Parallel Programming (`PPoPP '14`) | https://doi.org/10.1145/2555243.2555244 |
| `X3-P05` | Tongping Liu & Emery D. Berger | 2011 | SHERIFF: Precise Detection and Automatic Mitigation of False Sharing | ACM SIGPLAN OOPSLA '11 *(restored `2026-12-04` DOI)* | https://doi.org/10.1145/2048066.2048070 |
| `X3-P06` | Tongping Liu & Xu Liu | 2016 | Cheetah: Detecting False Sharing Efficiently and Effectively | IEEE/ACM CGO '16 *(restored `2026-12-04` DOI)* | https://doi.org/10.1145/2854038.2854039 |
| `X3-P07` | Mark D. Hill & Alan Jay Smith | 1989 | Evaluating Associativity in CPU Caches (`3C` Cache Miss Model) | *IEEE Transactions on Computers*, 38(12), 1612–1630 *(restored `2026-12-04` DOI)* | https://doi.org/10.1109/12.40842 |
| `X3-P08` | R. L. Mattson, J. Gecsei, D. R. Slutz & I. L. Traiger | 1970 | Evaluation Techniques for Storage Hierarchies (Stack Distance / `MRC`) | *IBM Systems Journal*, 9(2), 78–117 *(restored `2026-12-04` DOI)* | https://doi.org/10.1147/sj.92.0078 |
| `X3-P09` | Guilherme Ottoni & Bertrand Maher | 2017 | Optimizing Function Placement for Large-Scale Data-Center Applications (`HFSort`) | IEEE/ACM CGO '17 *(restored `2026-12-04` DOI)* | https://doi.org/10.1109/CGO.2017.7863743 |
| `X3-P10` | Andy Newell & Sergey Pupyrev | 2020 | Improved Basic Block Reordering (`ext-TSP`) | *IEEE Transactions on Computers*, 69(12), 1784–1794 *(restored `2026-12-04` DOI)* | https://doi.org/10.1109/TC.2020.2982888 |
| `X3-P11` | Kathleen Nichols & Van Jacobson | 2012 | Controlling Queue Delay (`CoDel`) | *Communications of the ACM*, 55(7), 42–50 *(restored `2026-12-04` DOI)* | https://doi.org/10.1145/2209249.2209264 |
| `X3-P12` | Yau-Tsun Steven Li & Sharad Malik | 1995 | Performance Analysis of Embedded Software Using Implicit Path Enumeration (`IPET`) | ACM LCTES / DAC '95 *(restored `2026-12-04` DOI)* | https://doi.org/10.1145/217474.217570 |
| `X3-P13` | Yizhou Su, Abhishek Dhanotia, Carlos Torres et al. (Meta) | 2025 | DCPerf: An Open-Source, Battle-Tested Performance Benchmark Suite for Datacenter Workloads | Proceedings of the 52nd Annual International Symposium on Computer Architecture (`ISCA '25`) *(restored `2026-12-04` DOI)* | https://doi.org/10.1145/3695053.3731411 |

---

## 3. Verified Python PEPs(`21` PEPs, Sorted Numerically)

| PEP | Title & Version / Status (Verified `2026-12-09`) | Official Link | Parts / Sources |
| :---: | :--- | :--- | :---: |
| **`PEP 412`** | Key-Sharing Dictionary | [https://peps.python.org/pep-0412/](https://peps.python.org/pep-0412/) | `V09` |
| **`PEP 552`** | Deterministic pycs | [https://peps.python.org/pep-0552/](https://peps.python.org/pep-0552/) | `V09` |
| **`PEP 562`** | Module `__getattr__` and `__dir__` (Python 3.7) | [https://peps.python.org/pep-0562/](https://peps.python.org/pep-0562/) | `V09` |
| **`PEP 604`** | Allow writing union types as `X \| Y` (`types.UnionType` evaluated at runtime in `isinstance()`, Python 3.10+) | [https://peps.python.org/pep-0604/](https://peps.python.org/pep-0604/) | `tri-03`, `reassess-01` (`M05`) |
| **`PEP 649`** | Deferred Evaluation of Annotations Using Descriptors (Python 3.14) | [https://peps.python.org/pep-0649/](https://peps.python.org/pep-0649/) | `V09` |
| **`PEP 659`** | Specializing Adaptive Interpreter (Python 3.11) | [https://peps.python.org/pep-0659/](https://peps.python.org/pep-0659/) | `V09` |
| **`PEP 669`** | Low Impact Monitoring for CPython (Python 3.12, Final) | [https://peps.python.org/pep-0669/](https://peps.python.org/pep-0669/) | `V09` |
| **`PEP 683`** | Immortal Objects, Using a Fixed Refcount (Python 3.12) | [https://peps.python.org/pep-0683/](https://peps.python.org/pep-0683/) | `V09` |
| **`PEP 684`** | A Per-Interpreter GIL (Python 3.12, Accepted) | [https://peps.python.org/pep-0684/](https://peps.python.org/pep-0684/) | `V09` |
| **`PEP 688`** | Making the Buffer Protocol Accessible in Python (Python 3.12) | [https://peps.python.org/pep-0688/](https://peps.python.org/pep-0688/) | `V09` |
| **`PEP 690`** | Lazy Imports (Rejected) | [https://peps.python.org/pep-0690/](https://peps.python.org/pep-0690/) | `V09` |
| **`PEP 703`** | Making the Global Interpreter Lock Optional in CPython (Accepted, 3.13 experimental / 3.14 supported) | [https://peps.python.org/pep-0703/](https://peps.python.org/pep-0703/) | `V09` |
| **`PEP 734`** | Multiple Interpreters in the Stdlib (Python 3.14, Accepted) | [https://peps.python.org/pep-0734/](https://peps.python.org/pep-0734/) | `V09` |
| **`PEP 744`** | JIT Compilation (`Informational`/`Draft`; development frozen by the Steering Council on `2026-06-05`, planned removal of experimental JIT in `3.16`) *(frozen `2026-06-05`, `PEP 836` withdrawn `2026-10-19`; `v3.16.0a2`/`main` still retain `Python/jit.c` as of `2026-12-09`, `X2-D32`)* | [https://peps.python.org/pep-0744/](https://peps.python.org/pep-0744/) | `V09`, `reassess-02` (`T3-D12`) |
| **`PEP 768`** | Safe external debugger interface for CPython (Python 3.14) | [https://peps.python.org/pep-0768/](https://peps.python.org/pep-0768/) | `V09` |
| **`PEP 779`** | Criteria for supported status for free-threaded Python (Python 3.14, Final) | [https://peps.python.org/pep-0779/](https://peps.python.org/pep-0779/) | `V09` |
| **`PEP 799`** | A dedicated profiling package for organizing Python profiling tools (`profiling.sampling` / Tachyon, Python 3.15) | [https://peps.python.org/pep-0799/](https://peps.python.org/pep-0799/) | `V09` |
| **`PEP 803`** | Stable ABI for Free-Threaded Builds (`abi3t`, Python 3.15+, supported by `PyO3 0.29+`) | [https://peps.python.org/pep-0803/](https://peps.python.org/pep-0803/) | `tri-03` (`T3-D01`) |
| **`PEP 810`** | Explicit lazy imports (Python 3.15, Accepted) | [https://peps.python.org/pep-0810/](https://peps.python.org/pep-0810/) | `V09` |
| **`PEP 836`** | JIT Go Brrr (*Withdrawn* on `2026-10-19` — formalizes removal of the experimental JIT in the `3.16` cycle) | [https://peps.python.org/pep-0836/](https://peps.python.org/pep-0836/) | `reassess-02` (`T3-D12`) |
| **`PEP 3118`** | Revising the Buffer Protocol (Python 3.0) | [https://peps.python.org/pep-3118/](https://peps.python.org/pep-3118/) | `V09` |

---

## 4. Canonical Public Engineering Wikis, Books & Vendor Manuals(`17` Public + `6` Local Sources)

| # | Canonical Public Handbook / Wiki | Verified Primary URL | Primary Layer(s) | Core Transferable Practices Harvested |
| :-: | :--- | :--- | :--- | :--- |
| 1 | **The Rust Performance Book** (N. Nethercote et al.) | `https://nnethercote.github.io/perf-book/` | `L2` / `L4` | Measure before optimizing; LTO/PGO/BOLT trade-offs; allocator selection (`jemalloc`/`mimalloc`); avoiding clones/allocs, `size_of` shrinking, `cargo-llvm-lines`, compile-time & binary-size checklists. |
| 2 | **Brendan Gregg's Performance Pages** (`USE`, `TSA`, Flame Graphs, `perf`) | `https://www.brendangregg.com/perf.html` (`usemethod.html`, `tsamethod.html`) | `L1`–`L3` / `L8` | `USE` method (Utilization, Saturation, Errors) for hardware/OS resources; `TSA` (Thread State Analysis) for off-CPU waits; `perf` + eBPF + differential Flame Graphs. |
| 3 | **Easyperf** & *Performance Analysis and Tuning on Modern CPUs* (D. Bakhvalov) | `https://easyperf.net/` | `L1` / `L2` | Top-Down Microarchitecture Analysis (`TMAM`), hardware PMU/PEBS/LBR workflows, code alignment (`JCC Erratum`), compiler vectorization & PGO/BOLT diagnostics. |
| 4 | **Agner Fog's Optimization Manuals** | `https://www.agner.org/optimize/` | `L1` / `L2` | Authoritative x86/x86-64/ARM instruction latency, reciprocal throughput, µop port tables, branch predictor internals, and C++/assembly optimization rules. |
| 5 | **What Every Programmer Should Know About Memory** (U. Drepper, 2007) | `https://people.freebsd.org/~lstewart/articles/cpumemory.pdf` | `L1` / `L3` | DRAM rows/banks, L1/L2/L3 cache associativity, TLB & huge pages, hardware prefetchers, NUMA access costs, cache-line false sharing, spatial/temporal locality. |
| 6 | **Algorithmica — High-Performance Computing** (S. Slotin) | `https://en.algorithmica.org/hpc/` | `L1` / `L2` / `L3` | Mathematically grounded cache-oblivious/cache-aware layouts (Eytzinger binary search, B-trees), SIMD vectorization, branchless programming, Roofline modeling. |
| 7 | **V8 Blog & Performance Docs** | `https://v8.dev/blog` | `L4` | Hidden classes (Maps), inline caches (`--log-ic`), Ignition → Sparkplug → Maglev → TurboFan tiering, pointer compression semantics, Orinoco GC, WasmGC. |
| 8 | **Chromium Speed & Telemetry Docs** | `https://chromium.googlesource.com/chromium/src/+/HEAD/docs/speed/` | `L5` / `L7` / `L8` | Multi-process memory accounting (`Private` vs `Shared` working set, `PartitionAlloc`), `Pinpoint` bisection (`min(KS, MWU)`), `Speedometer`, `gardener.md` sheriffing. |
| 9 | **Mozilla Firefox Performance Docs** | `https://firefox-source-docs.mozilla.org/performance/` | `L5` / `L7` / `L8` | `Gecko Profiler`, `about:memory`, Dark Matter Detector (`DMD`), `MOZ_PGO=1` build parity, `PerfCompare` (`MWU` + `Cliff's delta`), tree-closure & backout rules. |
| 10 | **Linux Kernel Docs (`mm`, `scheduler`, `perf`)** | `https://docs.kernel.org/` | `L3` | `EEVDF` scheduler (`6.6+`), `mTHP` (`defrag=defer`), `DAMON` active working-set monitoring, `PSI` pressure stall accounting, `cgroup v2`, `io_uring`. |
| 11 | **LLVM Benchmarking Guide** | `https://llvm.org/docs/Benchmarking.html` | `L2` / `L8` | Disabling turbo/SMT/frequency scaling, CPU shielding (`cset`), controlling link/env layout jitter, separating compile-time from run-time evaluation. |
| 12 | **NVIDIA CUDA C++ Best Practices Guide** | `https://docs.nvidia.com/cuda/cuda-c-best-practices-guide/` | `L1` / `L5` | APOD (Assess–Parallelize–Optimize–Deploy) cycle, coalesced global memory access, avoiding register spilling & shared-memory bank conflicts, occupancy vs ILP, `nsys`/`ncu`. |
| 13 | **Apple Performance & Metal Best Practices Docs** | `https://developer.apple.com/documentation/xcode/improving-your-app-s-performance` | `L1` / `L5` / `L7` | TBDR tile-based rendering, Unified Memory zero-copy, `MTLCommandBuffer` pipelining, `MetricKit`, `os_signpost`, `XCTMetric`, ProMotion `120 Hz` hitch budgets, `Jetsam` headroom. |
| 14 | **PyTorch Performance Tuning Guide** | `https://pytorch.org/tutorials/recipes/recipes/tuning_guide.html` | `L5` / `L7` | `pin_memory` + `non_blocking` async H2D transfers, `torch.compile` (Inductor), AMP (`bf16`/`fp8`), eliminating host-device sync points (`.item()`), `Kineto` profiling, NUMA/CPU pinning. |
| 15 | **PostgreSQL Performance Optimization Wiki** | `https://wiki.postgresql.org/wiki/Performance_Optimization` | `L6` | `EXPLAIN (ANALYZE, BUFFERS)`, `pg_stat_statements`, `shared_buffers`/`work_mem`/`effective_cache_size`, `autovacuum` bloat prevention, checkpoint smoothing, `pgbench -R`. |
| 16 | **High Performance Browser Networking (`HPBN`)** (I. Grigorik) | `https://www.hpbn.co/` | `L3` / `L6` / `L7` | TCP slow-start & CWND, TLS handshake/0-RTT costs, HTTP/2 multiplexing & head-of-line blocking, QUIC/HTTP/3, mobile radio RRC state transitions & battery tails. |
| 17 | **`web.dev/learn/performance` & AWS Builders' Library** | `https://web.dev/learn/performance` · `https://aws.amazon.com/builders-library/` | `L6` / `L7` / `L8` | `web.dev`: `LCP` 4 sub-parts, `INP` 3 sub-parts, `LoAF`, `bfcache`, `fetchpriority`, Speculation Rules. `AWS Builders' Library`: timeouts, exponential backoff with jitter, load shedding, shuffle sharding, static stability, safe deployments. |

#### Local Engineering Wiki & Contract Sources Harvested (Read-Only `2026-12-09`)

- **Consolidated Cross-Model Engineering Wiki (`24` self-contained pages):** `rnd/research/performance-and-benchmarks/wiki/index.md` — Final Phase 5 publication incorporating all `100` `X1`–`X3` arbitration verdicts, all `64` Run A + `17` net-new Run B executable formulas, and the executable `review.mjs` cross-model review kit.
- `goodfetch-platform/speed-research-2026-11-28.md` — Multi-agent spec `#624` telemetry (`42.6` agent-h, `1.83B` cached tokens), PostgreSQL `CREATE DATABASE ... TEMPLATE` (`847 → 180 ms/db`, `-54%` CI), Next.js Turbopack FS cache, RAM-first host saturation.
- `goodfetch-platform/benchmark-rules/handover.md` — Cap-audit enforcement (`?` for unmeasured, zero tolerance on measured figures, isolated `gate_<worktree>` DB).
- `fightroom/reports/2026-11-04-test-gating/` (`14` files) — Google TAP (`FACF` `97.5%`), Meta PTS (`95%` test / `99.9%` change recall), ISSRE 2019 RTS fixed-cost dominance (`30.6%` tests = `76%` wall time), Parry EASE 2025 correlated flake clusters (`75%`, mean size `13.5`).
- `llm-eval/` (`spec11-anti-bias`, `blind-review-remediation`, `v02-to-v04`) — Exact boundary-null NI floor `N >= 59`, `WCR2` ban in NI/equivalence, two-regime `FIXED_SUITE` variance, `M1`–`M5` sham/spike meta-audits, trusted-`origin/main` PR guards, `D1` `SwiftShader` vs GPU isolation + 3-cycle WebGL leak check.
- Goodfetch contracts & historical lab archives (`TESTING.md`, `docs/testing/benchmarking-host-contract.md`, `29` ADRs, `rnd/lab/reports/`) — Exclusive OS `flock`/`LockFileEx`, `strict-exclusive` vs `dev-isolated`, typed `Quality register`, `same_work` + `verified success` (`ADR 0025`), `0 €` spend policy (`ADR 0076`), plus Run B historical lab boundary lessons (`quiet-host-2026-10-10`, WCXB `504/511` label provenance, `markdown-wmb-2026-11-26`, `calibration.toml` `calibrated = false`, and CodSpeed `CV = 2.66%` analytical `0.4521`/`0.2261` derivation).

---

## 5. Carry-Forward Official Documentation, Crates & Ecosystem Sources

*Active OSS tools (`295`), archived repositories (`17` across `16` families), unarchived-retired/EOL warnings (`3`), and forensic mixed-license carve-outs (`21`) are maintained in [`09-oss-tools-catalog.md`](./09-oss-tools-catalog.md). The table below preserves all `258` non-overlapping official documentation pages, crate registries, agent skill repos, MCPs, and micro-utilities carried forward from `2026-12-04` with zero URL duplication.*

#### 4.4.3 Preserved `2026-12-04 §6.3` Carry-Forward Resources (`258` Non-Overlapping Unique URLs)

*Complementary baseline `2026-12-04` documentation anchors, micro-utilities, `14` external LLM skill families (`33` repos), `12` perf MCP servers (`27` repos), and `23` agentic benchmark repos not already emitted in [`09-oss-tools-catalog.md`](./09-oss-tools-catalog.md) or [`09-oss-tools-catalog.md`](./09-oss-tools-catalog.md) (`0` URL duplicates, `0` quarantined archived repos, `7` redirects canonicalized, and mixed-license baseline trees annotated).*

##### Microarchitecture, Binary, C/C++ & Compilers (34)

- **Empirical Roofline Toolkit (`CS-Roofline-Toolkit`)** — [https://bitbucket.org/berkeleylab/cs-roofline-toolkit](https://bitbucket.org/berkeleylab/cs-roofline-toolkit) *(`V02`)*
- **`DynamoRIO`** — [https://dynamorio.org](https://dynamorio.org) *(`V02`)*
- **`Frida`** — [https://frida.re/docs/home/](https://frida.re/docs/home/) *(`V02`)*
- `perflock` — [https://github.com/aclements/perflock](https://github.com/aclements/perflock) *(`V05`)*
- `pahole` (`dwarves`) — [https://github.com/acmel/dwarves](https://github.com/acmel/dwarves) *(`V05`)*
- **`ctgrind`** — [https://github.com/agl/ctgrind](https://github.com/agl/ctgrind) *(`V02`)* *(unresolved license `X3-18`: zero `LICENSE` files in 6-file repo; reuse terms unverified)*
- **`ChampSim`** — [https://github.com/ChampSim/ChampSim](https://github.com/ChampSim/ChampSim) *(`V02`)*
- Celero — [https://github.com/DigitalInBlue/Celero](https://github.com/DigitalInBlue/Celero) *(`V05`)*
- `bench` — [https://github.com/Gabriella439/bench](https://github.com/Gabriella439/bench) *(`V05`)*
- **`gem5`** — [https://github.com/gem5/gem5](https://github.com/gem5/gem5) *(`V02`)*
- **`BHive`** — [https://github.com/ithemal/bhive](https://github.com/ithemal/bhive) *(`V02`)*
- Nonius — [https://github.com/libnonius/nonius](https://github.com/libnonius/nonius) *(`V05`)*
- **LLVM `LNT`** — [https://github.com/llvm/llvm-lnt](https://github.com/llvm/llvm-lnt) *(`V02`, `V05`)*
- `multitime` — [https://github.com/ltratt/multitime](https://github.com/ltratt/multitime) *(`V05`)*
- **`llvm-compile-time-tracker`** — [https://github.com/nikic/llvm-compile-time-tracker](https://github.com/nikic/llvm-compile-time-tracker) *(`V02`)*
- **`cargo-show-asm`** — [https://github.com/pacak/cargo-show-asm](https://github.com/pacak/cargo-show-asm) *(`V02`, `V07`)*
- `hyperfine` — [https://github.com/sharkdp/hyperfine](https://github.com/sharkdp/hyperfine) *(`V05`, `V07`)*
- **`Sniper`** — [https://github.com/snipersim/snipersim](https://github.com/snipersim/snipersim) *(`V02`)* *(mixed license `X3-18`: `MIT` default + non-commercial `LICENSE.academic` on interval/ROB models)*
- **Godbolt Compiler Explorer** — [https://godbolt.org](https://godbolt.org) *(`V02`)*
- **LLVM `FileCheck`** — [https://llvm.org/docs/CommandGuide/FileCheck.html](https://llvm.org/docs/CommandGuide/FileCheck.html) *(`V02`)*
- **`llvm-mca`** — [https://llvm.org/docs/CommandGuide/llvm-mca.html](https://llvm.org/docs/CommandGuide/llvm-mca.html) *(`V02`, `V05`)*
- LLVM GWP-ASan — [https://llvm.org/docs/GwpAsan.html](https://llvm.org/docs/GwpAsan.html) *(`V03`)*
- **LLVM `LNT`** — [https://llvm.org/docs/lnt](https://llvm.org/docs/lnt) *(`V02`)*
- **Linux `perf_event_open(2)`** — [https://man7.org/linux/man-pages/man2/perf_event_open.2.html](https://man7.org/linux/man-pages/man2/perf_event_open.2.html) *(`V02`)*
- **`OSACA`** — [https://osaca.readthedocs.io/](https://osaca.readthedocs.io/) *(`V02`)*
- **`rustc-perf`** — [https://perf.rust-lang.org](https://perf.rust-lang.org) *(`V02`, `V05`)*
- **QEMU `TCG Plugins`** — [https://qemu-project.gitlab.io/qemu/devel/tcg-plugins.html](https://qemu-project.gitlab.io/qemu/devel/tcg-plugins.html) *(`V02`)*
- **`rr`** — [https://rr-project.org](https://rr-project.org) *(`V02`)*
- **`Sniper`** — [https://snipersim.org](https://snipersim.org) *(`V02`)* *(mixed license `X3-18`: `MIT` default + non-commercial `LICENSE.academic` on interval/ROB models)*
- **Intel `Pin`** — [https://software.intel.com/sites/landingpage/pintool/docs/current/Pin/html/index.html](https://software.intel.com/sites/landingpage/pintool/docs/current/Pin/html/index.html) *(`V02`)*
- **Valgrind `Callgrind`** — [https://valgrind.org/docs/manual/cl-manual.html](https://valgrind.org/docs/manual/cl-manual.html) *(`V02`)*
- valgrind.org/docs/manual/dh-manual.html — [https://valgrind.org/docs/manual/dh-manual.html](https://valgrind.org/docs/manual/dh-manual.html) *(`V03`)*
- AMD uProf — [https://www.amd.com/en/developer/uprof.html](https://www.amd.com/en/developer/uprof.html) *(`V05`)*
- **`gem5`** — [https://www.gem5.org](https://www.gem5.org) *(`V02`)*

##### Memory, OS Kernel, eBPF, Storage & Networking (26)

- Blog 2018 — [http://www.brendangregg.com/blog/2018-01-17/measure-working-set-size.html](http://www.brendangregg.com/blog/2018-01-17/measure-working-set-size.html) *(`V03`)*
- brendangregg.com/wss.html — [http://www.brendangregg.com/wss.html](http://www.brendangregg.com/wss.html) *(`V03`)*
- docs.kernel.org/accounting/psi.html — [https://docs.kernel.org/accounting/psi.html](https://docs.kernel.org/accounting/psi.html) *(`V03`)*
- docs.kernel.org/admin-guide/cgroup-v2.html — [https://docs.kernel.org/admin-guide/cgroup-v2.html](https://docs.kernel.org/admin-guide/cgroup-v2.html) *(`V03`)*
- docs.kernel.org/admin-guide/mm/damon/index.html — [https://docs.kernel.org/admin-guide/mm/damon/index.html](https://docs.kernel.org/admin-guide/mm/damon/index.html) *(`V03`)*
- docs.kernel.org/admin-guide/mm/hugetlbpage.html — [https://docs.kernel.org/admin-guide/mm/hugetlbpage.html](https://docs.kernel.org/admin-guide/mm/hugetlbpage.html) *(`V03`)*
- docs.kernel.org/admin-guide/mm/transhuge.html — [https://docs.kernel.org/admin-guide/mm/transhuge.html](https://docs.kernel.org/admin-guide/mm/transhuge.html) *(`V03`)*
- docs.kernel.org/filesystems/resctrl.html — [https://docs.kernel.org/filesystems/resctrl.html](https://docs.kernel.org/filesystems/resctrl.html) *(`V03`)*
- DAMON Design — [https://docs.kernel.org/mm/damon/design.html](https://docs.kernel.org/mm/damon/design.html) *(`V03`)*
- docs.kernel.org/trace/osnoise-tracer.html — [https://docs.kernel.org/trace/osnoise-tracer.html](https://docs.kernel.org/trace/osnoise-tracer.html) *(`V03`)*
- docs.kernel.org/trace/timerlat-tracer.html — [https://docs.kernel.org/trace/timerlat-tracer.html](https://docs.kernel.org/trace/timerlat-tracer.html) *(`V03`)*
- github.com/brendangregg/wss — [https://github.com/brendangregg/wss](https://github.com/brendangregg/wss) *(`V03`)*
- Dummynet — [https://github.com/luigirizzo/dummynet](https://github.com/luigirizzo/dummynet) *(`V03`)*
- Mininet — [https://github.com/mininet/mininet](https://github.com/mininet/mininet) *(`V03`)*
- sysjitter — [https://github.com/Xilinx-CNS/cns-sysjitter](https://github.com/Xilinx-CNS/cns-sysjitter) *(`V03`)*
- joemario.github.io/blog/2016/09/01/c2c-blog/ — [https://joemario.github.io/blog/2016/09/01/c2c-blog/](https://joemario.github.io/blog/2016/09/01/c2c-blog/) *(`V03`)*
- learn.microsoft.com/windows/win32/api/psapi/ns-psapi-process_memory_counters_ex2 — [https://learn.microsoft.com/windows/win32/api/psapi/ns-psapi-process_memory_counters_ex2](https://learn.microsoft.com/windows/win32/api/psapi/ns-psapi-process_memory_counters_ex2) *(`V03`)*
- man 5 proc_pid_smaps — [https://man7.org/linux/man-pages/man5/proc_pid_smaps.5.html](https://man7.org/linux/man-pages/man5/proc_pid_smaps.5.html) *(`V03`)*
- man7.org tc-netem(8) — [https://man7.org/linux/man-pages/man8/tc-netem.8.html](https://man7.org/linux/man-pages/man8/tc-netem.8.html) *(`V03`, `V05`)*
- Andrii Nakryiko (eBPF CO-RE / libbpf) — [https://nakryiko.com/](https://nakryiko.com/) *(`V03`)*
- GNU Binutils SFrame Spec — [https://sourceware.org/binutils/docs/sframe-spec.html](https://sourceware.org/binutils/docs/sframe-spec.html) *(`V03`)*
- kernel.org/doc/html/latest/filesystems/proc.html — [https://www.kernel.org/doc/html/latest/filesystems/proc.html](https://www.kernel.org/doc/html/latest/filesystems/proc.html) *(`V03`)*
- man7.org perf-lock(1) — [https://www.man7.org/linux/man-pages/man1/perf-lock.1.html](https://www.man7.org/linux/man-pages/man1/perf-lock.1.html) *(`V03`)*
- ns-3 — [https://www.nsnam.org](https://www.nsnam.org) *(`V03`)*
- snia.org/pts — [https://www.snia.org/pts](https://www.snia.org/pts) *(`V03`)*
- SQLite WAL — [https://www.sqlite.org/wal.html](https://www.sqlite.org/wal.html) *(`V03`)*

##### Rust Ecosystem (47)

- arxiv.org/abs/1608.03676 — [https://arxiv.org/abs/1608.03676](https://arxiv.org/abs/1608.03676) *(`V07`)*
- crates.io/crates/bolero — [https://crates.io/crates/bolero](https://crates.io/crates/bolero) *(`V07`)*
- crates.io/crates/bumpalo — [https://crates.io/crates/bumpalo](https://crates.io/crates/bumpalo) *(`V07`)*
- crates.io/crates/coz — [https://crates.io/crates/coz](https://crates.io/crates/coz) *(`V07`)*
- crates.io/crates/criterion — [https://crates.io/crates/criterion](https://crates.io/crates/criterion) *(`V07`)*
- crates.io/crates/dudect-bencher — [https://crates.io/crates/dudect-bencher](https://crates.io/crates/dudect-bencher) *(`V07`)*
- crates.io/crates/foldhash — [https://crates.io/crates/foldhash](https://crates.io/crates/foldhash) *(`V07`)*
- crates.io/crates/memory-stats — [https://crates.io/crates/memory-stats](https://crates.io/crates/memory-stats) *(`V07`)*
- crates.io/crates/regex — [https://crates.io/crates/regex](https://crates.io/crates/regex) *(`V07`)*
- crates.io/crates/stats_alloc — [https://crates.io/crates/stats_alloc](https://crates.io/crates/stats_alloc) *(`V07`)*
- crates.io/crates/tikv-jemallocator — [https://crates.io/crates/tikv-jemallocator](https://crates.io/crates/tikv-jemallocator) *(`V07`)*
- crates.io/crates/tokio-console — [https://crates.io/crates/tokio-console](https://crates.io/crates/tokio-console) *(`V07`)*
- tokio-eld — [https://crates.io/crates/tokio-eld](https://crates.io/crates/tokio-eld) *(`V03`)*
- crates.io/crates/typed-arena — [https://crates.io/crates/typed-arena](https://crates.io/crates/typed-arena) *(`V07`)*
- doc.rust-lang.org/rustc/profile-guided-optimization.html — [https://doc.rust-lang.org/rustc/profile-guided-optimization.html](https://doc.rust-lang.org/rustc/profile-guided-optimization.html) *(`V07`)*
- doc.rust-lang.org/std/hint/fn.black_box.html — [https://doc.rust-lang.org/std/hint/fn.black_box.html](https://doc.rust-lang.org/std/hint/fn.black_box.html) *(`V07`)*
- crossbeam_utils::CachePadded — [https://docs.rs/crossbeam-utils/latest/crossbeam_utils/struct.CachePadded.html](https://docs.rs/crossbeam-utils/latest/crossbeam_utils/struct.CachePadded.html) *(`V03`, `V07`)*
- docs.rs/dhat — [https://docs.rs/dhat/](https://docs.rs/dhat/) *(`V03`, `V07`)*
- docs.rs/divan/latest/divan/struct.AllocProfiler.html — [https://docs.rs/divan/latest/divan/struct.AllocProfiler.html](https://docs.rs/divan/latest/divan/struct.AllocProfiler.html) *(`V07`)*
- docs.rs/gungraun — [https://docs.rs/gungraun](https://docs.rs/gungraun) *(`V07`)*
- docs.rs/jemalloc_pprof — [https://docs.rs/jemalloc_pprof](https://docs.rs/jemalloc_pprof) *(`V07`)*
- docs.rs/peak_alloc — [https://docs.rs/peak_alloc](https://docs.rs/peak_alloc) *(`V07`)*
- docs.rs/rkyv — [https://docs.rs/rkyv](https://docs.rs/rkyv) *(`V07`)*
- docs.rs/tango-bench — [https://docs.rs/tango-bench](https://docs.rs/tango-bench) *(`V07`)*
- docs.rs/tokio-blocked — [https://docs.rs/tokio-blocked](https://docs.rs/tokio-blocked) *(`V07`)*
- docs.rs/tokio-eld — [https://docs.rs/tokio-eld](https://docs.rs/tokio-eld) *(`V07`)*
- docs.rs/tokio-metrics — [https://docs.rs/tokio-metrics](https://docs.rs/tokio-metrics) *(`V07`)*
- tokio::runtime::RuntimeMetrics — [https://docs.rs/tokio/latest/tokio/runtime/struct.RuntimeMetrics.html](https://docs.rs/tokio/latest/tokio/runtime/struct.RuntimeMetrics.html) *(`V03`, `V07`)*
- tokio_metrics — [https://docs.rs/tokio_metrics/latest/tokio_metrics/](https://docs.rs/tokio_metrics/latest/tokio_metrics/) *(`V03`)*
- docs.rs/tracing — [https://docs.rs/tracing](https://docs.rs/tracing) *(`V07`)*
- docs.rs/zerocopy — [https://docs.rs/zerocopy](https://docs.rs/zerocopy) *(`V07`)*
- github.com/awslabs/shuttle — [https://github.com/awslabs/shuttle](https://github.com/awslabs/shuttle) *(`V07`)*
- `cargo-criterion` — [https://github.com/bheisler/cargo-criterion](https://github.com/bheisler/cargo-criterion) *(`V05`, `V07`)*
- `iai` (legacy) — [https://github.com/bheisler/iai](https://github.com/bheisler/iai) *(`V05`)*
- github.com/cloudwego/sonic-rs — [https://github.com/cloudwego/sonic-rs](https://github.com/cloudwego/sonic-rs) *(`V07`)*
- `codspeed-rust` — [https://github.com/CodSpeedHQ/codspeed-rust](https://github.com/CodSpeedHQ/codspeed-rust) *(`V05`, `V07`)*
- `cargo-flamegraph` — [https://github.com/flamegraph-rs/flamegraph](https://github.com/flamegraph-rs/flamegraph) *(`V05`)* *(mixed license `X3-18`: `CDDL-1.0` `flamegraph.pl` vs `GPL-2.0-or-later` `difffolded.pl`)*
- github.com/Kobzol/cargo-pgo — [https://github.com/Kobzol/cargo-pgo](https://github.com/Kobzol/cargo-pgo) *(`V07`)*
- github.com/Kobzol/cargo-wizard — [https://github.com/Kobzol/cargo-wizard](https://github.com/Kobzol/cargo-wizard) *(`V07`)*
- github.com/nnethercote/perf-book — [https://github.com/nnethercote/perf-book](https://github.com/nnethercote/perf-book) *(`V07`)*
- github.com/nvzqz/static-assertions — [https://github.com/nvzqz/static-assertions](https://github.com/nvzqz/static-assertions) *(`V07`)*
- github.com/obi1kenobi/cargo-semver-checks — [https://github.com/obi1kenobi/cargo-semver-checks](https://github.com/obi1kenobi/cargo-semver-checks) *(`V07`)*
- `dudect-bencher` — [https://github.com/rozbb/dudect-bencher](https://github.com/rozbb/dudect-bencher) *(`V05`, `V07`)*
- github.com/rust-lang/measureme — [https://github.com/rust-lang/measureme](https://github.com/rust-lang/measureme) *(`V07`)*
- `pprof-rs` — [https://github.com/tikv/pprof-rs](https://github.com/tikv/pprof-rs) *(`V05`, `V07`)*
- github.com/wild-linker/wild — [https://github.com/wild-linker/wild](https://github.com/wild-linker/wild) *(`V07`)*
- nnethercote.github.io/perf-book — [https://nnethercote.github.io/perf-book/](https://nnethercote.github.io/perf-book/) *(`V07`)*

##### TypeScript / JS / V8 / Browser Ecosystem (39)

- **BrowserBench — Speedometer 3** — [https://browserbench.org/Speedometer3.0/](https://browserbench.org/Speedometer3.0/) *(`V08`)*
- **Chrome for Developers — Long Animation Frames API (LoAF)** — [https://developer.chrome.com/docs/web-platform/long-animation-frames](https://developer.chrome.com/docs/web-platform/long-animation-frames) *(`V08`)*
- **`@arethetypeswrong/cli` (`attw`, MIT)** — [https://github.com/arethetypeswrong/arethetypeswrong.github.io](https://github.com/arethetypeswrong/arethetypeswrong.github.io) *(`V08`)*
- **`@ark/attest` (ArkType, MIT)** — [https://github.com/arktypeio/arktype](https://github.com/arktypeio/arktype) *(`V08`)*
- **`@datadog/pprof` (Apache-2.0)** — [https://github.com/DataDog/pprof-nodejs](https://github.com/DataDog/pprof-nodejs) *(`V08`)*
- `viztracer` — [https://github.com/gaogaotiantian/viztracer](https://github.com/gaogaotiantian/viztracer) *(`V05`, `V09`)*
- Haskell `criterion` — [https://github.com/haskell/criterion](https://github.com/haskell/criterion) *(`V05`)*
- OCaml `core_bench` — [https://github.com/janestreet/core_bench](https://github.com/janestreet/core_bench) *(`V05`)*
- `pyinstrument` — [https://github.com/joerick/pyinstrument](https://github.com/joerick/pyinstrument) *(`V05`, `V09`)*
- `BenchmarkTools.jl` — [https://github.com/JuliaCI/BenchmarkTools.jl](https://github.com/JuliaCI/BenchmarkTools.jl) *(`V05`)*
- `Chairmarks.jl` — [https://github.com/LilithHafner/Chairmarks.jl](https://github.com/LilithHafner/Chairmarks.jl) *(`V05`)*
- **`@typescript/analyze-trace` (Microsoft)** — [https://github.com/microsoft/typescript-analyze-trace](https://github.com/microsoft/typescript-analyze-trace) *(`V08`)*
- **TypeScript Performance Wiki (`--extendedDiagnostics`, `--generateTrace`)** — [https://github.com/microsoft/TypeScript/wiki/Performance](https://github.com/microsoft/TypeScript/wiki/Performance) *(`V08`)*
- OCaml `bechamel` — [https://github.com/mirage/bechamel](https://github.com/mirage/bechamel) *(`V05`)*
- **`oxc` (`oxlint`, `oxfmt`, `oxc-transform`, MIT)** — [https://github.com/oxc-project/oxc](https://github.com/oxc-project/oxc) *(`V08`)*
- **`publint` (MIT)** — [https://github.com/publint/publint](https://github.com/publint/publint) *(`V08`)*
- `filprofiler` — [https://github.com/pythonspeed/filprofiler](https://github.com/pythonspeed/filprofiler) *(`V05`, `V09`)*
- **`rolldown` (MIT)** — [https://github.com/rolldown/rolldown](https://github.com/rolldown/rolldown) *(`V08`)*
- **Standard Schema Specification (`@standard-schema/spec`)** — [https://github.com/standard-schema/standard-schema](https://github.com/standard-schema/standard-schema) *(`V08`)*
- **`deoptigate`** (`MIT`; replaced by `Deopt Explorer`, see also `Turbolev`) — [https://github.com/thlorenz/deoptigate](https://github.com/thlorenz/deoptigate) *(`V08`, `T3-D10`)*
- `Vitest` — [https://github.com/vitest-dev/vitest](https://github.com/vitest-dev/vitest) *(`V05`)*
- **Node.js Official Docs — Asynchronous context tracking (`AsyncLocalStorage`, `AsyncContextFrame`)** — [https://nodejs.org/api/async_context.html](https://nodejs.org/api/async_context.html) *(`V08`)*
- Node.js `perf_hooks` (`ELU` & `monitorEventLoopDelay`) — [https://nodejs.org/api/perf_hooks.html](https://nodejs.org/api/perf_hooks.html) *(`V03`, `V08`)*
- **Node.js Official Docs — V8 module (`getHeapStatistics`, `writeHeapSnapshot`)** — [https://nodejs.org/api/v8.html](https://nodejs.org/api/v8.html) *(`V08`)*
- **Schema Benchmarks** — [https://schemabenchmarks.dev](https://schemabenchmarks.dev) *(`V08`)*
- **Standard Schema Specification (`@standard-schema/spec`)** — [https://standardschema.dev](https://standardschema.dev) *(`V08`)*
- **`Perfetto` (Apache-2.0)** — [https://ui.perfetto.dev](https://ui.perfetto.dev) *(`V08`)*
- **V8 Official Blog — Concurrent marking in V8** — [https://v8.dev/blog/concurrent-marking](https://v8.dev/blog/concurrent-marking) *(`V08`)*
- **V8 Official Blog — Elements kinds in V8** — [https://v8.dev/blog/elements-kinds](https://v8.dev/blog/elements-kinds) *(`V08`)*
- **V8 Official Blog — Leaving the Sea of Nodes (Turboshaft)** — [https://v8.dev/blog/leaving-the-sea-of-nodes](https://v8.dev/blog/leaving-the-sea-of-nodes) *(`V08`)*
- **V8 Official Blog — Maglev** — [https://v8.dev/blog/maglev](https://v8.dev/blog/maglev) *(`V08`)*
- **V8 Official Blog — Trash talk: the Orinoco garbage collector** — [https://v8.dev/blog/orinoco-garbage-collector](https://v8.dev/blog/orinoco-garbage-collector) *(`V08`)*
- **V8 Official Blog — Orinoco: young generation garbage collection** — [https://v8.dev/blog/orinoco-parallel-scavenger](https://v8.dev/blog/orinoco-parallel-scavenger) *(`V08`)*
- **V8 Official Blog — Pointer Compression in V8** — [https://v8.dev/blog/pointer-compression](https://v8.dev/blog/pointer-compression) *(`V08`)*
- **V8 Official Blog — Sparkplug** — [https://v8.dev/blog/sparkplug](https://v8.dev/blog/sparkplug) *(`V08`)*
- **V8 Official Blog — System Analyzer (Indicium)** — [https://v8.dev/blog/system-analyzer](https://v8.dev/blog/system-analyzer) *(`V08`)*
- **V8 Official Docs — Linux `perf` integration (`--perf-prof`, `--interpreted-frames-native-stack`, `perf inject --jit`)** — [https://v8.dev/docs/linux-perf](https://v8.dev/docs/linux-perf) *(`V08`)*
- **`vitest` (`vitest bench`, MIT)** — [https://vitest.dev/guide/features.html#benchmarking](https://vitest.dev/guide/features.html#benchmarking) *(`V08`)*
- **web.dev — Interaction to Next Paint (INP)** — [https://web.dev/articles/inp](https://web.dev/articles/inp) *(`V08`)*

##### Python / CPython Ecosystem (24)

- **What's New in Python 3.14 & 3.15** (tail-calling interpreter, free-threading, Tachyon, incremental GC revert in 3.14.5) — [https://docs.python.org/3.14/whatsnew/3.14.html](https://docs.python.org/3.14/whatsnew/3.14.html) *(`V09`)*
- **What's New in Python 3.14 & 3.15** (tail-calling interpreter, free-threading, Tachyon, incremental GC revert in 3.14.5) — [https://docs.python.org/3.15/whatsnew/3.15.html](https://docs.python.org/3.15/whatsnew/3.15.html) *(`V09`)*
- **CPython Memory Management Docs** (`pymalloc`, `mimalloc`, `PYTHONMALLOC=malloc`) — [https://docs.python.org/3/c-api/memory.html](https://docs.python.org/3/c-api/memory.html) *(`V09`)*
- **Python How-To : Support for the Linux `perf` profiler** (`PYTHONPERFSUPPORT`, `-X perf`, `-X perf_jit`, `sys.activate_stack_trampoline`) — [https://docs.python.org/3/howto/perf_profiling.html](https://docs.python.org/3/howto/perf_profiling.html) *(`V09`)*
- **`aiomonitor`** (Apache-2.0) — [https://github.com/aio-libs/aiomonitor](https://github.com/aio-libs/aiomonitor) *(`V09`)*
- **`importtime-waterfall`** (MIT) — [https://github.com/asottile/importtime-waterfall](https://github.com/asottile/importtime-waterfall) *(`V09`)*
- **Astral `ty`** (1.0 Stable, December 2026) — [https://github.com/astral-sh/ty](https://github.com/astral-sh/ty) *(`V09`)*
- **`memray`** (Apache-2.0) — [https://github.com/bloomberg/pytest-memray](https://github.com/bloomberg/pytest-memray) *(`V09`)*
- **`specialist`** (MIT) — [https://github.com/brandtbucher/specialist](https://github.com/brandtbucher/specialist) *(`V09`)*
- **`pytest-codspeed`** (MIT) — [https://github.com/CodSpeedHQ/pytest-codspeed](https://github.com/CodSpeedHQ/pytest-codspeed) *(`V09`)*
- **Meta `Pyrefly`** (v1.5.0, November 2026) — [https://github.com/pyrefly-org/pyrefly](https://github.com/pyrefly-org/pyrefly) *(`V09`)*
- **`orjson`** (Apache-2.0 / MIT / MPL-2.0) — [https://github.com/ijl/orjson](https://github.com/ijl/orjson) *(`V09`)*
- **`uvloop`** (MIT / Apache-2.0) — [https://github.com/MagicStack/uvloop](https://github.com/MagicStack/uvloop) *(`V09`)*
- **`objgraph`** (MIT) — [https://github.com/mgedmin/objgraph](https://github.com/mgedmin/objgraph) *(`V09`)*
- **`msgspec`** (BSD-3-Clause) — [https://github.com/msgspec/msgspec](https://github.com/msgspec/msgspec) *(`V09`)*
- **`tuna`** (GPL-3.0) — [https://github.com/nschloe/tuna](https://github.com/nschloe/tuna) *(`V09`)*
- **`pympler`** (Apache-2.0) — [https://github.com/pympler/pympler](https://github.com/pympler/pympler) *(`V09`)*
- **`pyperf`** (MIT) — [https://github.com/python/pyperformance](https://github.com/python/pyperformance) *(`V09`)*
- **`line_profiler`** (BSD-3-Clause) — [https://github.com/pyutils/line_profiler](https://github.com/pyutils/line_profiler) *(`V09`)* *(mixed notice `X3 §3.3`: `BSD-3-Clause` + PSF notice on `timers.c`)*
- **`pytest-run-parallel`** (MIT) — [https://github.com/Quansight-Labs/pytest-run-parallel](https://github.com/Quansight-Labs/pytest-run-parallel) *(`V09`)*
- **`yappi`** (MIT) — [https://github.com/sumerc/yappi](https://github.com/sumerc/yappi) *(`V09`)*
- **`uvloop`** (MIT / Apache-2.0) — [https://github.com/Vizonex/Winloop](https://github.com/Vizonex/Winloop) *(`V09`)*
- **`guppy3`** (MIT) — [https://github.com/zhuyifei1999/guppy3](https://github.com/zhuyifei1999/guppy3) *(`V09`)*
- **`PyO3`** (Apache-2.0 / MIT, migration `py.detach` / `Python::attach` in 0.26) — [https://pyo3.rs/](https://pyo3.rs/) *(`V09`)*

##### Load, Storage, Networking, Databases & Chaos (19)

- `Pumba` — [https://github.com/alexei-led/pumba](https://github.com/alexei-led/pumba) *(`V05`)*
- `GoReplay` — [https://github.com/probelabs/goreplay](https://github.com/probelabs/goreplay) *(`V05`, fixed `T3-A11`)* *(mixed license `X3-18`: `LGPL-3.0`+exception + `CC-BY-SA-4.0` `doc/` + proprietary `COMM-LICENSE` `pro.go`)*
- `TRex` — [https://github.com/cisco-system-traffic-generator/trex-core](https://github.com/cisco-system-traffic-generator/trex-core) *(`V05`)* *(mixed license `X3-18`: `Apache-2.0` server + `GPL-2.0-or-later` Scapy client/server)*
- `ClickHouse` (`clickhouse-benchmark` & perf CI) — [https://github.com/ClickHouse/ClickHouse](https://github.com/ClickHouse/ClickHouse) *(`V05`)*
- `bombardier` — [https://github.com/codesenberg/bombardier](https://github.com/codesenberg/bombardier) *(`V05`)*
- `drill` — [https://github.com/fcsonline/drill](https://github.com/fcsonline/drill) *(`V05`)*
- `Fortio` — [https://github.com/fortio/fortio](https://github.com/fortio/fortio) *(`V05`)*
- `netperf` — [https://github.com/HewlettPackard/netperf](https://github.com/HewlettPackard/netperf) *(`V05`)*
- `LitmusChaos` — [https://github.com/litmuschaos/litmus](https://github.com/litmuschaos/litmus) *(`V05`)*
- `ReWrk` — [https://github.com/lnx-search/rewrk](https://github.com/lnx-search/rewrk) *(`V05`)*
- `autocannon` — [https://github.com/mcollina/autocannon](https://github.com/mcollina/autocannon) *(`V05`)*
- `Tsung` — [https://github.com/processone/tsung](https://github.com/processone/tsung) *(`V05`)*
- `hey` — [https://github.com/rakyll/hey](https://github.com/rakyll/hey) *(`V05`)*
- `memtier_benchmark` — [https://github.com/redis/memtier_benchmark](https://github.com/redis/memtier_benchmark) *(`V05`)*
- `Valkey` (`valkey-benchmark`) & `Redis` (`redis-benchmark`) — [https://github.com/redis/redis](https://github.com/redis/redis) *(`V05`)*
- `tcpcopy` — [https://github.com/session-replay-tools/tcpcopy](https://github.com/session-replay-tools/tcpcopy) *(`V05`)*
- `Goose` — [https://github.com/tag1consulting/goose](https://github.com/tag1consulting/goose) *(`V05`)*
- `wrk` (*Modified Apache 2.0 License v2.0.1*, renaming clause 4(e)) — [https://github.com/wg/wrk](https://github.com/wg/wrk) *(`V05`, split `T3-A08`)*
- `pgbench` — [https://www.postgresql.org/docs/current/pgbench.html](https://www.postgresql.org/docs/current/pgbench.html) *(`V05`)*

##### Continuous Benchmarking, Continuous Profiling & Case Studies (13)

- `MongoDB DSI & E-Divisive` (Daly et al., ICPE 2020) — [https://arxiv.org/abs/2003.00584](https://arxiv.org/abs/2003.00584) *(`V05`)*
- `CodSpeed` — [https://github.com/CodSpeedHQ/codspeed](https://github.com/CodSpeedHQ/codspeed) *(`V05`)*
- `Meta Dynolog` — [https://github.com/facebookincubator/dynolog](https://github.com/facebookincubator/dynolog) *(`V05`)*
- `Meta Strobelight` — [https://github.com/facebookincubator/strobelight](https://github.com/facebookincubator/strobelight) *(`V05`)*
- `google/autofdo` (`create_llvm_prof`) — [https://github.com/google/autofdo](https://github.com/google/autofdo) *(`V05`)*
- `Google Fleetbench` — [https://github.com/google/fleetbench](https://github.com/google/fleetbench) *(`V05`)*
- `google/llvm-propeller` — [https://github.com/google/llvm-propeller](https://github.com/google/llvm-propeller) *(`V05`)*
- `Magic-Trace` — [https://github.com/janestreet/magic-trace](https://github.com/janestreet/magic-trace) *(`V05`)*
- `Phoronix Test Suite` — [https://github.com/phoronix-test-suite/phoronix-test-suite](https://github.com/phoronix-test-suite/phoronix-test-suite) *(`V05`)*
- `TigerBeetle` & `VOPR` — [https://github.com/tigerbeetle/tigerbeetle](https://github.com/tigerbeetle/tigerbeetle) *(`V05`)*
- `Nyrkiö` — [https://nyrkio.com/](https://nyrkio.com/) *(`V05`)*
- `Google-Wide Profiling` (Ren et al., IEEE Micro 2010) — [https://research.google/pubs/google-wide-profiling-a-continuous-profiling-infrastructure-for-data-centers/](https://research.google/pubs/google-wide-profiling-a-continuous-profiling-infrastructure-for-data-centers/) *(`V05`)*
- `SQLite CPU & Micro-Optimizations` (`speedtest1`) — [https://www.sqlite.org/cpu.html](https://www.sqlite.org/cpu.html) *(`V05`)*

##### Other Languages, Methodology & Standards (9)

- gernot-heiser.org/benchmarking-crimes.html — [https://gernot-heiser.org/benchmarking-crimes.html](https://gernot-heiser.org/benchmarking-crimes.html) *(`V04`)*
- github.com/Netflix/concurrency-limits — [https://github.com/Netflix/concurrency-limits](https://github.com/Netflix/concurrency-limits) *(`V04`)*
- sci.greensoftware.foundation — [https://sci.greensoftware.foundation/](https://sci.greensoftware.foundation/) *(`V04`)*
- sre.google/sre-book/monitoring-distributed-systems — [https://sre.google/sre-book/monitoring-distributed-systems/](https://sre.google/sre-book/monitoring-distributed-systems/) *(`V04`)*
- brendangregg.com/tsamethod.html — [https://www.brendangregg.com/tsamethod.html](https://www.brendangregg.com/tsamethod.html) *(`V04`)*
- brendangregg.com/usemethod.html — [https://www.brendangregg.com/usemethod.html](https://www.brendangregg.com/usemethod.html) *(`V04`)*
- perfdynamics.com — [https://www.perfdynamics.com/](https://www.perfdynamics.com/) *(`V04`)*
- sigplan.org/Resources/EmpiricalEvaluation — [https://www.sigplan.org/Resources/EmpiricalEvaluation/](https://www.sigplan.org/Resources/EmpiricalEvaluation/) *(`V04`)*
- spec.org/cpu2017/Docs/runrules.html — [https://www.spec.org/cpu2017/Docs/runrules.html](https://www.spec.org/cpu2017/Docs/runrules.html) *(`V04`)*

##### Newly Verified OSS Harnesses & Industrial Case Studies (`v2` — 10 harnesses + 13 case studies) (9)

- `DeathStarBench` (`Apache-2.0`/`GPLv2`, end-to-end microservices) — [https://github.com/delimitrou/DeathStarBench](https://github.com/delimitrou/DeathStarBench) *(`v2` `tri-03`)*
- `DCPerf` / `Benchpress` (Meta, `MIT`, datacenter workloads) — [https://github.com/facebookresearch/DCPerf](https://github.com/facebookresearch/DCPerf) *(`v2` `tri-03`)*
- DuckDB Benchmarking (`Regression.yml` A/B 5 iterations) — [https://duckdb.org/docs/2.0/dev/benchmark](https://duckdb.org/docs/2.0/dev/benchmark) *(`v2` `tri-03`)*
- ScyllaDB Performance Regression & `latte` — [https://github.com/scylladb/scylla-cluster-tests/blob/master/docs/performance/results-and-regression.md](https://github.com/scylladb/scylla-cluster-tests/blob/master/docs/performance/results-and-regression.md) *(`v2` `tri-03`)*
- FoundationDB Simulation & Circus Testing — [https://apple.github.io/foundationdb/testing.html](https://apple.github.io/foundationdb/testing.html) *(`v2` `tri-03`)*
- PostgreSQL `pgbench` (`-R` *schedule lag*) — [https://www.postgresql.org/docs/19/pgbench.html](https://www.postgresql.org/docs/19/pgbench.html) *(`v2` `tri-03`)*
- AWS Firecracker A/B (`tools/ab_test.py`) — [https://github.com/firecracker-microvm/firecracker](https://github.com/firecracker-microvm/firecracker) *(`v2` `tri-03`)*
- `aws/aperf` (`Apache-2.0`, local Rust CLI) — [https://github.com/aws/aperf](https://github.com/aws/aperf) *(`v2` `tri-03`)*
- `profile-bee` (`MIT`, local Rust/eBPF profiling) — [https://github.com/zz85/profile-bee](https://github.com/zz85/profile-bee) *(`v2` `tri-03`)*

##### LLM Skills (`SKILL.md`), Performance MCP Servers & Agentic Ecosystem (`v2` — 14 families + 12 MCP servers) (38)

- `agentskills/agentskills` (`Apache-2.0` + docs `CC-BY-4.0`, `SKILL.md` specification) — [https://github.com/agentskills/agentskills](https://github.com/agentskills/agentskills) *(`v2` `11`, `tri-03`)*
- `agentskills.io` (official `SKILL.md` specification) — [https://agentskills.io/specification](https://agentskills.io/specification) *(`v2` `tri-03`)*
- `vercel-labs/skills` (`MIT`, CLI `SKILL.md`) — [https://github.com/vercel-labs/skills](https://github.com/vercel-labs/skills) *(`v2` `11`, `tri-03`)*
- `TiesPetersen/SkillBenchmark` (`MIT`, A/B skill benchmark) — [https://github.com/TiesPetersen/SkillBenchmark](https://github.com/TiesPetersen/SkillBenchmark) *(`v2` `11`, `tri-03`)*
- `anthropics/skills` (generalist catalog, 0 perf skills) — [https://github.com/anthropics/skills](https://github.com/anthropics/skills) *(`v2` `11`, `tri-03`)*
- `mohitmishra786/low-level-dev-skills` (`MIT`, systems/Linux) — [https://github.com/mohitmishra786/low-level-dev-skills](https://github.com/mohitmishra786/low-level-dev-skills) *(`v2` `11`, `tri-03`)*
- `huiali/rust-skills` (`MIT`) — [https://github.com/huiali/rust-skills](https://github.com/huiali/rust-skills) *(`v2` `11`, `tri-03`)*
- `rewrite-rs/skills` (`BSD-3-Clause`) — [https://github.com/rewrite-rs/skills](https://github.com/rewrite-rs/skills) *(`v2` `11`, `tri-03`)*
- `addyosmani/agent-skills` (`MIT`, perf checklists) — [https://github.com/addyosmani/agent-skills](https://github.com/addyosmani/agent-skills) *(`v2` `11`, `tri-03`)*
- `michael-denyer/pstack-claude` (`MIT`) — [https://github.com/michael-denyer/pstack-claude](https://github.com/michael-denyer/pstack-claude) *(`v2` `11`, `tri-03`)*
- `wieslawsoltes/Performance-Skill` (`MIT`) — [https://github.com/wieslawsoltes/Performance-Skill](https://github.com/wieslawsoltes/Performance-Skill) *(`v2` `11`, `tri-03`)*
- `jc1122/perf-benchmark-skill` (`MIT`) — [https://github.com/jc1122/perf-benchmark-skill](https://github.com/jc1122/perf-benchmark-skill) *(`v2` `11`, `tri-03`)*
- `samber/cc-skills-golang` (`MIT`, serial measurement rule) — [https://github.com/samber/cc-skills-golang](https://github.com/samber/cc-skills-golang) *(`v2` `11`, `tri-03`)*
- `eduardo-sl/go-agent-skills` (`MIT`) — [https://github.com/eduardo-sl/go-agent-skills](https://github.com/eduardo-sl/go-agent-skills) *(`v2` `11`, `tri-03`)*
- Perfetto Official AI Skill (`Apache-2.0`, priority for Collie traces) — [https://perfetto.dev/docs/getting-started/using-ai](https://perfetto.dev/docs/getting-started/using-ai) *(`v2` `11`, `tri-03`)*
- `vercel-labs/agent-skills` (`MIT`, `website/` only post-ADR 0137) — [https://github.com/vercel-labs/agent-skills](https://github.com/vercel-labs/agent-skills) *(`v2` `11`, `tri-03`)*
- `cloudflare/skills` (`Apache-2.0`, `website/` only) — [https://github.com/cloudflare/skills](https://github.com/cloudflare/skills) *(`v2` `11`, `tri-03`)*
- `addyosmani/web-quality-skills` (`MIT`, `website/` only) — [https://github.com/addyosmani/web-quality-skills](https://github.com/addyosmani/web-quality-skills) *(`v2` `11`, `tri-03`)*
- `secondsky/claude-skills` (`MIT`) — [https://github.com/secondsky/claude-skills](https://github.com/secondsky/claude-skills) *(`v2` `11`, `tri-03`)*
- `supabase/agent-skills` (`MIT`, PG/Supabase Sinks) — [https://github.com/supabase/agent-skills](https://github.com/supabase/agent-skills) *(`v2` `11`, `tri-03`)*
- `planetscale/database-skills` (`MIT`, PG Sinks) — [https://github.com/planetscale/database-skills](https://github.com/planetscale/database-skills) *(`v2` `11`, `tri-03`)*
- `neondatabase/agent-skills` (`Apache-2.0`) — [https://github.com/neondatabase/agent-skills](https://github.com/neondatabase/agent-skills) *(`v2` `11`, `tri-03`)*
- `0xDarkMatter/claude-mods` (`MIT`, `sqlite-ops`) — [https://github.com/0xDarkMatter/claude-mods](https://github.com/0xDarkMatter/claude-mods) *(`v2` `11`, `tri-03`)*
- `grafana/skills` (`Apache-2.0`, `grafana-k6` & `grafana-lgtm`) — [https://github.com/grafana/skills](https://github.com/grafana/skills) *(`v2` `11`, `tri-03`)*
- `KimDoubleB/grafana-k6-skills` (`MIT`) — [https://github.com/KimDoubleB/grafana-k6-skills](https://github.com/KimDoubleB/grafana-k6-skills) *(`v2` `11`, `tri-03`)*
- `gatling/gatling-ai-extensions` (`Apache-2.0`) — [https://github.com/gatling/gatling-ai-extensions](https://github.com/gatling/gatling-ai-extensions) *(`v2` `11`, `tri-03`)*
- `getsentry/skills` (`Apache-2.0`, out-of-stack) — [https://github.com/getsentry/skills](https://github.com/getsentry/skills) *(`v2` `11`, `tri-03`)*
- `datadog-labs/agent-skills` (`MIT`, fixed `T3-E02`, out-of-stack) — [https://github.com/datadog-labs/agent-skills](https://github.com/datadog-labs/agent-skills) *(`v2` `tri-03`)*
- `microsoft/playwright-mcp` (`Apache-2.0`, local MCP) — [https://github.com/microsoft/playwright-mcp](https://github.com/microsoft/playwright-mcp) *(`v2` `11`, `tri-03`)*
- `danielsogl/lighthouse-mcp-server` (`MIT`, MCP `website/`) — [https://github.com/danielsogl/lighthouse-mcp-server](https://github.com/danielsogl/lighthouse-mcp-server) *(`v2` `11`, `tri-03`)*
- `jparkerweb/mcp-sqlite` (`MIT`, MCP SQLite WAL) — [https://github.com/jparkerweb/mcp-sqlite](https://github.com/jparkerweb/mcp-sqlite) *(`v2` `11`, `tri-03`)*
- `antarikshc/perfetto-mcp` (`Apache-2.0`, MCP Perfetto Python) — [https://github.com/antarikshc/perfetto-mcp](https://github.com/antarikshc/perfetto-mcp) *(`v2` `11`, `tri-03`)*
- `grafana/mcp-grafana` (`Apache-2.0`, LGTM + Pyroscope self-hosted) — [https://github.com/grafana/mcp-grafana](https://github.com/grafana/mcp-grafana) *(`v2` `11`, `tri-03`)*
- `grafana/mcp-k6` (`AGPL-3.0`, experimental `50 VU / 5 min`) — [https://github.com/grafana/mcp-k6](https://github.com/grafana/mcp-k6) *(`v2` `11`, `tri-03`)*
- `prometheus/prometheus-mcp` (`Apache-2.0`, PromQL) — [https://github.com/prometheus/prometheus-mcp](https://github.com/prometheus/prometheus-mcp) *(`v2` `11`, `tri-03`)*
- `eunomia-bpf/MCPtrace` (`MIT`, `sudo` required without validation) — [https://github.com/eunomia-bpf/MCPtrace](https://github.com/eunomia-bpf/MCPtrace) *(`v2` `11`, `tri-03`)*
- `sched-ext/scx` (`GPL-2.0`, `scxtop`) — [https://github.com/sched-ext/scx](https://github.com/sched-ext/scx) *(`v2` `11`, `tri-03`)*
- `link0-o/PerfLens` (`Apache-2.0`, early-stage local MCP) — [https://github.com/link0-o/PerfLens](https://github.com/link0-o/PerfLens) *(`v2` `11`, `tri-03`)*

---

## 6. Preserved Goodfetch Baseline Repository Paths Index(`197` Verified `2026-12-04` Paths + `2026-12-09` Delta Notes)

> *All `197` paths verified on disk at `2026-12-04` commit `b9186e5910` are preserved below with live `2026-12-09` (`HEAD 2e1d14659f`, `+566` commits) drift annotations: `ci/quality-register.toml` (`55` enforced / `137` telemetry / `4` exceptions; `X40` retired), `.size-limit.json` (`19` entries), `ci/perf-reference.toml` (`7` accepted), hardened `ci/t3-run.sh` & `xtask/src/perf/` (v4 perf cache), while `goodfetch-bench` `B01`/`B04`/`B05` remain open and `4` historical `2026-12-04` paths (`xtask/compare-collie`, `bench/adapters/playwright`, `bench/node_modules`, `rnd/research/2026-12-02-oss-competitor...`) are explicitly flagged absent at `HEAD 2e1d14659f` (`[UNVERIFIED — MEMORY]`).*


#### ADRs (`docs/adr/`) (29)

- [`docs/adr/0019-direct-cdp-driver-with-the-guard-as-reference.md`](../../../../docs/adr/0019-direct-cdp-driver-with-the-guard-as-reference.md) *(`reassess-01` `M04`)*
- [`docs/adr/0023-costly-controls-switchable-and-reported.md`](../../../../docs/adr/0023-costly-controls-switchable-and-reported.md) *(`reassess-01` `M04`)*
- [`docs/adr/0025-benchmark-per-verified-result-on-the-proving-ground.md`](../../../../docs/adr/0025-benchmark-per-verified-result-on-the-proving-ground.md) *(`V01`)*
- [`docs/adr/0032-one-repository-build-once-publish-per-registry-tiered-ci.md`](../../../../docs/adr/0032-one-repository-build-once-publish-per-registry-tiered-ci.md) *(`reassess-01` `M04`)*
- [`docs/adr/0040-one-resource-governor-per-engine-sized-from-measured-load.md`](../../../../docs/adr/0040-one-resource-governor-per-engine-sized-from-measured-load.md) *(`V01`)*
- [`docs/adr/0046-a-per-user-response-cache-off-by-default-with-revalidate-and-replay.md`](../../../../docs/adr/0046-a-per-user-response-cache-off-by-default-with-revalidate-and-replay.md) *(`V01`)*
- [`docs/adr/0049-supported-self-hosted-targets-and-the-exposed-daemon.md`](../../../../docs/adr/0049-supported-self-hosted-targets-and-the-exposed-daemon.md) *(`reassess-01` `M04`, `N06`)*
- [`docs/adr/0057-one-binary-carries-every-capability-under-a-size-budget-ci-enforces.md`](../../../../docs/adr/0057-one-binary-carries-every-capability-under-a-size-budget-ci-enforces.md) *(`V01`)*
- [`docs/adr/0060-distributed-and-crash-behaviour-is-simulated-on-tokio-model-checked-and-faulted-at-io-seams.md`](../../../../docs/adr/0060-distributed-and-crash-behaviour-is-simulated-on-tokio-model-checked-and-faulted-at-io-seams.md) *(`V01`)*
- [`docs/adr/0061-three-test-suites-each-run-by-one-just-command-under-a-time-budget.md`](../../../../docs/adr/0061-three-test-suites-each-run-by-one-just-command-under-a-time-budget.md) *(`V01`)*
- [`docs/adr/0062-tests-sit-beside-their-code-and-share-one-test-support-written-once.md`](../../../../docs/adr/0062-tests-sit-beside-their-code-and-share-one-test-support-written-once.md) *(`reassess-01` `M04`)*
- [`docs/adr/0064-tests-are-never-retried-and-unpinned-checks-run-as-live-checks.md`](../../../../docs/adr/0064-tests-are-never-retried-and-unpinned-checks-run-as-live-checks.md) *(`V01`)*
- [`docs/adr/0067-security-is-tested-per-trust-boundary-with-secret-canaries-and-private-fuzzing.md`](../../../../docs/adr/0067-security-is-tested-per-trust-boundary-with-secret-canaries-and-private-fuzzing.md) *(`V01`)*
- [`docs/adr/0071-performance-budgets-are-counted-per-change-and-time-is-measured-on-the-reference-host.md`](../../../../docs/adr/0071-performance-budgets-are-counted-per-change-and-time-is-measured-on-the-reference-host.md) *(`V01`)*
- [`docs/adr/0072-every-feature-in-a-generated-inventory-has-a-passing-test-and-code-coverage-and-mutants-are-signals.md`](../../../../docs/adr/0072-every-feature-in-a-generated-inventory-has-a-passing-test-and-code-coverage-and-mutants-are-signals.md) *(`V01`)*
- [`docs/adr/0074-the-goodfetch-chromium-is-gated-where-it-is-built-against-a-control-build-of-the-same-revision.md`](../../../../docs/adr/0074-the-goodfetch-chromium-is-gated-where-it-is-built-against-a-control-build-of-the-same-revision.md) *(`V01`)*
- [`docs/adr/0076-tests-and-ci-run-on-free-tiers-and-ai-calls-go-through-the-vercel-ai-gateway.md`](../../../../docs/adr/0076-tests-and-ci-run-on-free-tiers-and-ai-calls-go-through-the-vercel-ai-gateway.md) *(`V01`)*
- [`docs/adr/0087-each-product-is-an-executable-crate-that-links-only-its-crates-and-has-its-own-size-budget.md`](../../../../docs/adr/0087-each-product-is-an-executable-crate-that-links-only-its-crates-and-has-its-own-size-budget.md) *(`V01`)*
- [`docs/adr/0094-both-products-are-released-and-signed-together-and-each-test-runs-on-collie-unless-it-needs-foxhound.md`](../../../../docs/adr/0094-both-products-are-released-and-signed-together-and-each-test-runs-on-collie-unless-it-needs-foxhound.md) *(`reassess-01` `M04`)*
- [`docs/adr/0108-while-the-repository-is-private-the-release-suite-runs-its-macos-cells-on-the-owners-machine-and-its-hosted-cells-under-a-ceiling.md`](../../../../docs/adr/0108-while-the-repository-is-private-the-release-suite-runs-its-macos-cells-on-the-owners-machine-and-its-hosted-cells-under-a-ceiling.md) *(`reassess-01` `M04`)*
- [`docs/adr/0134-absolute-ceilings-and-performance-targets-join-the-per-change-budget-and-m1-ends-with-an-optimization-pass.md`](../../../../docs/adr/0134-absolute-ceilings-and-performance-targets-join-the-per-change-budget-and-m1-ends-with-an-optimization-pass.md) *(`V01`)*
- [`docs/adr/0135-while-the-repository-is-private-the-owners-machine-runs-the-pull-request-tier-in-a-throwaway-linux-vm-and-private-fuzzing-nightly.md`](../../../../docs/adr/0135-while-the-repository-is-private-the-owners-machine-runs-the-pull-request-tier-in-a-throwaway-linux-vm-and-private-fuzzing-nightly.md) *(`V01`)*
- [`docs/adr/0137-the-console-leaves-both-products-and-the-engine-and-the-owners-monitoring-tool-is-designed-apart.md`](../../../../docs/adr/0137-the-console-leaves-both-products-and-the-engine-and-the-owners-monitoring-tool-is-designed-apart.md) *(`reassess-01` `M04`, `C16`)*
- [`docs/adr/0138-a-page-is-analysed-once-costly-features-are-settings-and-run-state-commits-in-groups-at-a-chosen-durability-level.md`](../../../../docs/adr/0138-a-page-is-analysed-once-costly-features-are-settings-and-run-state-commits-in-groups-at-a-chosen-durability-level.md) *(`V01`)*
- [`docs/adr/0140-every-shared-per-unit-path-has-one-owner-module-a-cost-contract-of-counted-work-and-a-benchmark.md`](../../../../docs/adr/0140-every-shared-per-unit-path-has-one-owner-module-a-cost-contract-of-counted-work-and-a-benchmark.md) *(`V01`)*
- [`docs/adr/0141-the-kennel-is-a-tray-tool-of-its-own-workspace-that-reaches-the-daemon-as-an-observing-person-surface-and-is-published-apart-from-the-products.md`](../../../../docs/adr/0141-the-kennel-is-a-tray-tool-of-its-own-workspace-that-reaches-the-daemon-as-an-observing-person-surface-and-is-published-apart-from-the-products.md) *(`reassess-01` `M04`, `C16`)*
- [`docs/adr/0142-a-runs-state-lives-in-memory-its-run-file-is-written-in-batches-and-a-clean-stop-writes-everything.md`](../../../../docs/adr/0142-a-runs-state-lives-in-memory-its-run-file-is-written-in-batches-and-a-clean-stop-writes-everything.md) *(`V01`)*
- [`docs/adr/0143-a-crawls-browsers-grow-with-its-concurrency-a-browser-is-recycled-for-growth-after-its-warm-up-and-a-sessions-page-serves-its-next-request.md`](../../../../docs/adr/0143-a-crawls-browsers-grow-with-its-concurrency-a-browser-is-recycled-for-growth-after-its-warm-up-and-a-sessions-page-serves-its-next-request.md) *(`V01`)*
- [`docs/adr/0147-a-pages-fields-are-read-in-one-call-on-every-tier-and-a-push-takes-one-record-or-several.md`](../../../../docs/adr/0147-a-pages-fields-are-read-in-one-call-on-every-tier-and-a-push-takes-one-record-or-several.md) *(`V01`)*

#### Documentation, Configuration & Root Manifests (27)

- [`.agents/skills/quiet-benchmarking/SKILL.md`](../../../../.agents/skills/quiet-benchmarking/SKILL.md) *(`reassess-01` `M10`, `tri-03`)*
- [`.agents/skills/README.md`](../../../../.agents/skills/README.md) *(`tri-03` §6.1)*
- [`.cargo/config.toml`](../../../../.cargo/config.toml) *(`V07`)*
- [`.config/nextest.toml`](../../../../.config/nextest.toml) *(`V01`, `V07`)*
- [`.size-limit.json`](../../../../.size-limit.json) *(`V01`, `V08`)* — *(`2026-12-09` delta: `19` entries, `+4` since `2026-12-04`)*
- [`AGENTS.md`](../../../../AGENTS.md) *(`V01`)*
- [`Cargo.toml`](../../../../Cargo.toml) *(`V01`, `V07`)*
- [`ci/runtimes.toml`](../../../../ci/runtimes.toml) *(`reassess-01` `C10`, `T3-D05`)*
- [`clippy.toml`](../../../../clippy.toml) *(`V07`)*
- [`docs/testing/benchmarking-host-contract.md`](../../../../docs/testing/benchmarking-host-contract.md) *(`V01`)*
- [`docs/testing/checks-by-role.md`](../../../../docs/testing/checks-by-role.md) *(`V01`)*
- [`docs/testing/flaky-tests-and-live-checks.md`](../../../../docs/testing/flaky-tests-and-live-checks.md) *(`V01`)*
- [`docs/testing/goodfetch-chromium.md`](../../../../docs/testing/goodfetch-chromium.md) *(`V01`)*
- [`docs/testing/merging.md`](../../../../docs/testing/merging.md) *(`V01`)*
- [`docs/testing/performance-budgets.md`](../../../../docs/testing/performance-budgets.md) *(`V01`, `V08`, `V09`)*
- [`docs/testing/property-tests-fuzzing-and-doctests.md`](../../../../docs/testing/property-tests-fuzzing-and-doctests.md) *(`V01`)*
- [`docs/testing/sdk-and-cli-tests.md`](../../../../docs/testing/sdk-and-cli-tests.md) *(`V09`)*
- [`docs/testing/simulation-model-checking-and-crash-testing.md`](../../../../docs/testing/simulation-model-checking-and-crash-testing.md) *(`V01`)*
- [`docs/testing/suites-commands-and-time-budgets.md`](../../../../docs/testing/suites-commands-and-time-budgets.md) *(`V01`)*
- [`GLOSSARY.md`](../../../../GLOSSARY.md) *(`V01`)*
- [`package.json`](../../../../package.json) *(`V08`)*
- [`pnpm-workspace.yaml`](../../../../pnpm-workspace.yaml) *(`V08`)*
- [`pyproject.toml`](../../../../pyproject.toml) *(`V09`)*
- [`rust-toolchain.toml`](../../../../rust-toolchain.toml) *(`V07`)*
- [`TESTING.md`](../../../../TESTING.md) *(`V01`, `V09`)*
- [`tsconfig.base.json`](../../../../tsconfig.base.json) *(`V08`)*
- [`vitest.config.ts`](../../../../vitest.config.ts) *(`V08`)*

#### Gate Harness (`xtask/`, `ci/`) (38)

- [`ci/fuzz-check.sh`](../../../../ci/fuzz-check.sh) *(`V01`)*
- [`ci/fuzz-nightly.sh`](../../../../ci/fuzz-nightly.sh) *(`V01`, `V07`)*
- [`ci/fuzz-user.sh`](../../../../ci/fuzz-user.sh) *(`V01`)*
- [`ci/gate-host.sh`](../../../../ci/gate-host.sh) *(`V01`)*
- [`ci/just/perf.just`](../../../../ci/just/perf.just) *(`V01`)*
- [`ci/known-failures.toml`](../../../../ci/known-failures.toml) *(`V01`)*
- [`ci/loom.toml`](../../../../ci/loom.toml) *(`V07`)*
- [`ci/miri.toml`](../../../../ci/miri.toml) *(`V07`)*
- [`ci/musl/cargo`](../../../../ci/musl/cargo) *(`V07`)*
- [`ci/musl/link-cc`](../../../../ci/musl/link-cc) *(`V07`)*
- [`ci/perf-reference.toml`](../../../../ci/perf-reference.toml) *(`V01`)* — *(`2026-12-09` delta: `7` `[[accepted]]` entries, `+4` since `2026-12-04`)*
- [`ci/perf.sh`](../../../../ci/perf.sh) *(`V07`)*
- [`ci/pgo/x86_64-unknown-linux-musl`](../../../../ci/pgo/x86_64-unknown-linux-musl) *(`V01`)*
- [`ci/quality-register.toml`](../../../../ci/quality-register.toml) *(`V01`)* — *(`2026-12-09` delta: `55` enforced / `137` telemetry / `4` exceptions; `X40` retired)*
- [`ci/release/rc-benchmark.sh`](../../../../ci/release/rc-benchmark.sh) *(`V01`)*
- [`ci/t3-debt.sh`](../../../../ci/t3-debt.sh) *(`V01`)*
- [`ci/t3-run.sh`](../../../../ci/t3-run.sh) *(`V01`)* — *(`2026-12-09` delta: hardened per-phase manifest exits & fail-closed JUnit snapshots)*
- [`ci/test-health/constrained.sh`](../../../../ci/test-health/constrained.sh) *(`V08`)*
- [`xtask/compare-collie`] *(absent at HEAD)* *(`V01`)* — *(`2026-12-09` delta: historical `2026-12-04` path absent at `HEAD 2e1d14659f` `[UNVERIFIED — MEMORY]`)*
- [`xtask/src/counts.rs`](../../../../xtask/src/counts.rs) *(`V01`)*
- [`xtask/src/gate/host.rs`](../../../../xtask/src/gate/host.rs) *(`V01`)*
- [`xtask/src/perf/budget.rs`](../../../../xtask/src/perf/budget.rs) *(`V08`)*
- [`xtask/src/perf/checkpoint_series.rs`](../../../../xtask/src/perf/checkpoint_series.rs) *(`V01`)*
- [`xtask/src/perf/measure.rs`](../../../../xtask/src/perf/measure.rs) *(`V08`)*
- [`xtask/src/perf`](../../../../xtask/src/perf) *(`V01`)*
- [`xtask/src/pgo/refresh.rs`](../../../../xtask/src/pgo/refresh.rs) *(`reassess-01` `B03`)*
- [`xtask/src/pgo/training.rs`](../../../../xtask/src/pgo/training.rs) *(`reassess-01` `B02`, `B03`)*
- [`xtask/src/pgo/validate.rs`](../../../../xtask/src/pgo/validate.rs) *(`reassess-01` `B03`)*
- [`xtask/src/register/manifest.rs`](../../../../xtask/src/register/manifest.rs) *(`V01`)*
- [`xtask/src/rss/ceilings.rs`](../../../../xtask/src/rss/ceilings.rs) *(`V01`)*
- [`xtask/src/rss/crawl.rs`](../../../../xtask/src/rss/crawl.rs) *(`reassess-01` `B02`, `B08`)*
- [`xtask/src/rss/peak.rs`](../../../../xtask/src/rss/peak.rs) *(`reassess-01` `M07`)*
- [`xtask/src/rss/report.rs`](../../../../xtask/src/rss/report.rs) *(`reassess-01` `M09`)*
- [`xtask/src/rss`](../../../../xtask/src/rss) *(`V01`)*
- [`xtask/src/size/budget.rs`](../../../../xtask/src/size/budget.rs) *(`V01`)*
- [`xtask/src/size`](../../../../xtask/src/size) *(`V01`)*
- [`xtask/src/targets/measured.rs`](../../../../xtask/src/targets/measured.rs) *(`reassess-01` `B08`)*
- [`xtask/src/targets`](../../../../xtask/src/targets) *(`V01`)*

#### Benchmark Harness (`goodfetch-bench/`, `bench/`, `proving-ground/`) (23)

- [`bench/adapters/playwright`] *(absent at HEAD)* *(`V01`)* — *(`2026-12-09` delta: historical `2026-12-04` path absent at `HEAD 2e1d14659f` `[UNVERIFIED — MEMORY]`)*
- [`bench/node_modules`] *(absent at HEAD)* *(`V01`)* — *(`2026-12-09` delta: historical `2026-12-04` path absent at `HEAD 2e1d14659f` `[UNVERIFIED — MEMORY]`)*
- [`bench/review-windows.toml`](../../../../bench/review-windows.toml) *(`V01`)*
- [`goodfetch-bench/calibration.toml`](../../../../goodfetch-bench/calibration.toml) *(`V01`)*
- [`goodfetch-bench/competitors`](../../../../goodfetch-bench/competitors) *(`V01`)*
- [`goodfetch-bench/scaffolds`](../../../../goodfetch-bench/scaffolds) *(`V01`)*
- [`goodfetch-bench/src/baseline.rs`](../../../../goodfetch-bench/src/baseline.rs) *(`V01`)*
- [`goodfetch-bench/src/bricks.rs`](../../../../goodfetch-bench/src/bricks.rs) *(`V01`)*
- [`goodfetch-bench/src/calibrate.rs`](../../../../goodfetch-bench/src/calibrate.rs) *(`reassess-01` `B04`, `B11`)*
- [`goodfetch-bench/src/calibration.rs`](../../../../goodfetch-bench/src/calibration.rs) *(`reassess-01` `B11`)*
- [`goodfetch-bench/src/compare.rs`](../../../../goodfetch-bench/src/compare.rs) *(`V01`)*
- [`goodfetch-bench/src/identity.rs`](../../../../goodfetch-bench/src/identity.rs) *(`V01`)*
- [`goodfetch-bench/src/lib.rs`](../../../../goodfetch-bench/src/lib.rs) *(`V01`)*
- [`goodfetch-bench/src/lock.rs`](../../../../goodfetch-bench/src/lock.rs) *(`V01`)*
- [`goodfetch-bench/src/main.rs`](../../../../goodfetch-bench/src/main.rs) *(`V01`)* — *(`2026-12-09` delta: `B01`/`B04`/`B05` still open on live `HEAD 2e1d14659f`)*
- [`goodfetch-bench/src/open_loop.rs`](../../../../goodfetch-bench/src/open_loop.rs) *(`V01`)*
- [`goodfetch-bench/src/pgo.rs`](../../../../goodfetch-bench/src/pgo.rs) *(`V07`)*
- [`goodfetch-bench/src/platform/linux.rs`](../../../../goodfetch-bench/src/platform/linux.rs) *(`V07`)*
- [`goodfetch-bench/src/profiler.rs`](../../../../goodfetch-bench/src/profiler.rs) *(`V07`)*
- [`goodfetch-bench/src/release_gate.rs`](../../../../goodfetch-bench/src/release_gate.rs) *(`V01`)*
- [`goodfetch-bench/src/stats.rs`](../../../../goodfetch-bench/src/stats.rs) *(`V01`, `V07`)*
- [`goodfetch-bench/src/telemetry.rs`](../../../../goodfetch-bench/src/telemetry.rs) *(`reassess-01` `C12`)*
- [`goodfetch-bench/src/valgrind.rs`](../../../../goodfetch-bench/src/valgrind.rs) *(`V07`)*

#### Rust Crates (`crates/`) (21)

- [`crates/foxhound`](../../../../crates/foxhound) *(`V01`)*
- [`crates/foxhound/goodfetch-foxhound/examples/counts-extraction.rs`](../../../../crates/foxhound/goodfetch-foxhound/examples/counts-extraction.rs) *(`V01`)*
- [`crates/foxhound/goodfetch-foxhound/examples/counts.rs`](../../../../crates/foxhound/goodfetch-foxhound/examples/counts.rs) *(`V01`)*
- [`crates/foxhound/goodfetch-frontier/tests/it/seeds_in_memory.rs`](../../../../crates/foxhound/goodfetch-frontier/tests/it/seeds_in_memory.rs) *(`V01`)*
- [`crates/goodfetch-counted-work`](../../../../crates/goodfetch-counted-work) *(`V01`)*
- [`crates/goodfetch-counted-work/src/lib.rs`](../../../../crates/goodfetch-counted-work/src/lib.rs) *(`V01`, `V07`)*
- [`crates/goodfetch-counted-work/src/sync.rs`](../../../../crates/goodfetch-counted-work/src/sync.rs) *(`V07`)*
- [`crates/goodfetch-engine/benches/heap.rs`](../../../../crates/goodfetch-engine/benches/heap.rs) *(`V07`)*
- [`crates/goodfetch-engine/benches/instructions.rs`](../../../../crates/goodfetch-engine/benches/instructions.rs) *(`V07`)*
- [`crates/goodfetch-engine/build.rs`](../../../../crates/goodfetch-engine/build.rs) *(`V07`)*
- [`crates/goodfetch-engine/examples/counts.rs`](../../../../crates/goodfetch-engine/examples/counts.rs) *(`V01`)*
- [`crates/goodfetch-engine/src/endpoint/tests.rs`](../../../../crates/goodfetch-engine/src/endpoint/tests.rs) *(`V07`)*
- [`crates/goodfetch-engine/src/engine_context.rs`](../../../../crates/goodfetch-engine/src/engine_context.rs) *(`V07`)*
- [`crates/goodfetch-engine/src/heap.rs`](../../../../crates/goodfetch-engine/src/heap.rs) *(`V07`)*
- [`crates/goodfetch-engine/tests/it/heap.rs`](../../../../crates/goodfetch-engine/tests/it/heap.rs) *(`V01`)*
- [`crates/goodfetch-page/examples/counts.rs`](../../../../crates/goodfetch-page/examples/counts.rs) *(`V01`)*
- [`crates/goodfetch-runtime/src/lib.rs`](../../../../crates/goodfetch-runtime/src/lib.rs) *(`V07`)*
- [`crates/goodfetch-simulation`](../../../../crates/goodfetch-simulation) *(`V01`)*
- [`crates/goodfetch-simulation/src/lib.rs`](../../../../crates/goodfetch-simulation/src/lib.rs) *(`V01`)*
- [`crates/goodfetch-test-support/src/callgrind.rs`](../../../../crates/goodfetch-test-support/src/callgrind.rs) *(`V01`)*
- [`crates/goodfetch-test-support/src/counting_vfs.rs`](../../../../crates/goodfetch-test-support/src/counting_vfs.rs) *(`V01`, `V07`)*

#### TypeScript SDKs & Website (`sdks/typescript/`, `website/`) (11)

- [`sdks/typescript/collie-client/src/attached-engine.ts`](../../../../sdks/typescript/collie-client/src/attached-engine.ts) *(`V08`)*
- [`sdks/typescript/collie-client/src/framing.ts`](../../../../sdks/typescript/collie-client/src/framing.ts) *(`V08`)*
- [`sdks/typescript/collie-client/src/rpc.ts`](../../../../sdks/typescript/collie-client/src/rpc.ts) *(`V08`)*
- [`sdks/typescript/collie-client/src/schema.ts`](../../../../sdks/typescript/collie-client/src/schema.ts) *(`V08`)*
- [`sdks/typescript/collie-client/src/stream.ts`](../../../../sdks/typescript/collie-client/src/stream.ts) *(`V08`)*
- [`sdks/typescript/collie-client/src/websocket-transport.ts`](../../../../sdks/typescript/collie-client/src/websocket-transport.ts) *(`V08`)*
- [`sdks/typescript/collie/src/protocol-counts.test.ts`](../../../../sdks/typescript/collie/src/protocol-counts.test.ts) *(`V08`)*
- [`sdks/typescript/collie/tests/install.install.test.ts`](../../../../sdks/typescript/collie/tests/install.install.test.ts) *(`V08`)*
- [`sdks/typescript/foxhound/src/workers.ts`](../../../../sdks/typescript/foxhound/src/workers.ts) *(`V08`)*
- [`website/package.json`](../../../../website/package.json) *(`V08`)*
- [`website/tests/pages-axe.spec.ts`](../../../../website/tests/pages-axe.spec.ts) *(`V08`)*

#### Python SDKs (`sdks/python/`) (15)

- [`sdks/python/collie-client/pyproject.toml`](../../../../sdks/python/collie-client/pyproject.toml) *(`V09`)*
- [`sdks/python/collie-client/src/goodfetch_collie_client/__init__.py`](../../../../sdks/python/collie-client/src/goodfetch_collie_client/__init__.py) *(`V09`)*
- [`sdks/python/collie-client/src/goodfetch_collie_client/_attached_engine.py`](../../../../sdks/python/collie-client/src/goodfetch_collie_client/_attached_engine.py) *(`V09`)*
- [`sdks/python/collie-client/src/goodfetch_collie_client/_framing.py`](../../../../sdks/python/collie-client/src/goodfetch_collie_client/_framing.py) *(`V09`)*
- [`sdks/python/collie-client/src/goodfetch_collie_client/_opening_loop.py`](../../../../sdks/python/collie-client/src/goodfetch_collie_client/_opening_loop.py) *(`V09`)*
- [`sdks/python/collie-client/src/goodfetch_collie_client/_rpc.py`](../../../../sdks/python/collie-client/src/goodfetch_collie_client/_rpc.py) *(`V09`)*
- [`sdks/python/collie-client/src/goodfetch_collie_client/_shared_subscription.py`](../../../../sdks/python/collie-client/src/goodfetch_collie_client/_shared_subscription.py) *(`V09`)*
- [`sdks/python/collie-client/src/goodfetch_collie_client/_websocket_transport.py`](../../../../sdks/python/collie-client/src/goodfetch_collie_client/_websocket_transport.py) *(`V09`)*
- [`sdks/python/collie-client/src/goodfetch_collie_client/portal.py`](../../../../sdks/python/collie-client/src/goodfetch_collie_client/portal.py) *(`V09`)*
- [`sdks/python/collie-client/src/goodfetch_collie_client/schema.py`](../../../../sdks/python/collie-client/src/goodfetch_collie_client/schema.py) *(`V09`)*
- [`sdks/python/collie-client/tests/unit/test_client_import_cost.py`](../../../../sdks/python/collie-client/tests/unit/test_client_import_cost.py) *(`V09`)*
- [`sdks/python/collie/src/goodfetch_collie/__init__.py`](../../../../sdks/python/collie/src/goodfetch_collie/__init__.py) *(`V09`)*
- [`sdks/python/collie/tests/integration/test_collie_attached.py`](../../../../sdks/python/collie/tests/integration/test_collie_attached.py) *(`V09`)*
- [`sdks/python/collie/tests/unit/test_protocol_counts.py`](../../../../sdks/python/collie/tests/unit/test_protocol_counts.py) *(`V09`)*
- [`sdks/python/foxhound/tests/integration/test_import_cost.py`](../../../../sdks/python/foxhound/tests/integration/test_import_cost.py) *(`V09`)*

#### R&D Archives (`rnd/` — inspiration only) (27)

- [`rnd/lab`](../../../../rnd/lab) *(`V01`)*
- [`rnd/lab/README.md`](../../../../rnd/lab/README.md) *(`V01`)*
- [`rnd/lab/claims`](../../../../rnd/lab/claims) *(`V01`)*
- [`rnd/lab/decisions`](../../../../rnd/lab/decisions) *(`V01`)*
- [`rnd/lab/hosts/local-controlled.json`](../../../../rnd/lab/hosts/local-controlled.json) *(`V01`)*
- [`rnd/research`](../../../../rnd/research) *(`V01`)*
- [`rnd/research/performance-and-benchmarks/archive/2026-10-07-benchmark-and-runtime.md`](../archive/2026-10-07-benchmark-and-runtime.md) *(`V01`)*
- [`rnd/research/performance-and-benchmarks/archive/2026-10-07-benchmark-audit-followup.md`](../archive/2026-10-07-benchmark-audit-followup.md) *(`V01`)*
- [`rnd/research/competition/archive/2026-10-07-crawl-engines.md`](../../competition/archive/2026-10-07-crawl-engines.md) *(`V01`)*
- [`rnd/research/architecture-and-engines/crawl-and-storage/archive/2026-10-07-lab-storage-engineering.md`](../../architecture-and-engines/crawl-and-storage/archive/2026-10-07-lab-storage-engineering.md) *(`V01`)*
- [`rnd/research/testing-and-ci/2026-10-07-lab-testing-engineering.md`](../../testing-and-ci/2026-10-07-lab-testing-engineering.md) *(`V01`)*
- [`rnd/research/performance-and-benchmarks/archive/2026-10-07-stagehand-cdp-latency.md`](../archive/2026-10-07-stagehand-cdp-latency.md) *(`V01`)*
- [`rnd/research/architecture-and-engines/crawl-and-storage/archive/2026-10-08-workflow-and-shared-sqlite.md`](../../architecture-and-engines/crawl-and-storage/archive/2026-10-08-workflow-and-shared-sqlite.md) *(`V01`)*
- [`rnd/research/engineering-methods/2026-10-31-llm-planning-cross-cutting-failures`](../../engineering-methods/2026-10-31-llm-planning-cross-cutting-failures/) *(`V01`)*
- [`rnd/research/architecture-and-engines/crawl-and-storage/2026-11-01-per-unit-path-architecture/strand-a-crawlers.md`](../../architecture-and-engines/crawl-and-storage/2026-11-01-per-unit-path-architecture/strand-a-crawlers.md) *(`V01`)*
- [`rnd/research/architecture-and-engines/crawl-and-storage/2026-11-06-cheap-rule-matching-and-streaming.md`](../../architecture-and-engines/crawl-and-storage/2026-11-06-cheap-rule-matching-and-streaming.md) *(`V01`)*
- [`rnd/research/architecture-and-engines/crawl-and-storage/2026-11-06-crawler-frontier-persistence.md`](../../architecture-and-engines/crawl-and-storage/2026-11-06-crawler-frontier-persistence.md) *(`V01`)*
- [`rnd/research/performance-and-benchmarks/2026-11-06-peak-memory/2026-11-06-foxhound-peak-memory.md`](../2026-11-06-peak-memory/2026-11-06-foxhound-peak-memory.md) *(`V01`)*
- [`rnd/research/performance-and-benchmarks/2026-11-06-spider-gap.md`](../2026-11-06-spider-gap.md) *(`V01`)*
- [`rnd/research/architecture-and-engines/crawl-and-storage/2026-11-06-spider-main-text.md`](../../architecture-and-engines/crawl-and-storage/2026-11-06-spider-main-text.md) *(`V01`)*
- [`rnd/research/performance-and-benchmarks/2026-11-06-peak-memory/2026-11-07-peak-memory-cuts.md`](../2026-11-06-peak-memory/2026-11-07-peak-memory-cuts.md) *(`V01`)*
- [`rnd/research/performance-and-benchmarks/2026-11-06-peak-memory/2026-11-07-peak-memory-gap.md`](../2026-11-06-peak-memory/2026-11-07-peak-memory-gap.md) *(`V01`)*
- [`rnd/research/competition/2026-11-07-rust-competitors.md`](../../competition/2026-11-07-rust-competitors.md) *(`V01`)*
- [`rnd/research/architecture-and-engines/crawl-and-storage/2026-11-12-filter-lists-blocking-without-pause.md`](../../architecture-and-engines/crawl-and-storage/2026-11-12-filter-lists-blocking-without-pause.md) *(`V01`)*
- [`rnd/research/performance-and-benchmarks/2026-11-12-main-base-run.md`](../2026-11-12-main-base-run.md) *(`V01`)*
- [`rnd/research/competition/2026-12-02-oss-competitors-landscape.md`] *(absent at HEAD)* *(`V01`)* — *(`2026-12-09` delta: historical `2026-12-04` path absent at `HEAD 2e1d14659f` `[UNVERIFIED — MEMORY]`)*
- [`rnd/research/README.md`](../../../../rnd/research/README.md) *(`V01`)*

#### Other Repository Files (6)

- [`.oxlintrc.json`](../../../../.oxlintrc.json) *(`V08`)*
- [`docs/adr`](../../../../docs/adr) *(`V01`)*
- [`docs/root/benchmarks.md`](../../../../docs/root/benchmarks.md) *(`V01`)*
- [`docs/testing`](../../../../docs/testing) *(`V01`)*
- [`playwright.config.ts`](../../../../playwright.config.ts) *(`V08`)*
- [`test-support/python/src/goodfetch_test_support/protocol_counts.py`](../../../../test-support/python/src/goodfetch_test_support/protocol_counts.py) *(`V09`)*
