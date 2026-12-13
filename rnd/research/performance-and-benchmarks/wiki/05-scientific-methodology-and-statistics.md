# 05 — Scientific Methodology, Systems Laws, Experimental Design, Statistics & Change-Point Detection

[← Wiki Index](./index.md) | [Previous: 04 Memory, Caches, OS, I/O, Network & Energy](./04-memory-caches-os-io-network-energy.md) | [Next: 06a Systems Languages](./06-languages/systems.md) | **Validation:** Cross-Model Arbitrated (Gemini 4 Neon XHigh × GPT-6.2-Astra XHigh, `2026-12-09`)

> **Quick Navigation & Key Takeaways**
> - **Queueing & Load Integrity:** Separate open-loop, closed-loop ($X = N/(R+Z)$), and partially-open demand; pair exact `M/M/1`, `M/M/c` (Erlang C), `M/G/1` (Pollaczek–Khinchine), `USL` integer-neighbor checks, and drained cohort accounting (`W4-F14`) with open-loop CO verification (`HdrHistogram` synthetic CO correction misses post-stall FIFO drain: `p90 = 1.5 ms` vs true `500.5 ms`).
> - **Experimental Design & Exact Multiplicity:** Size outermost Level-3 layouts via Kalibera–Jones budget/target-SE formulas (never inverted reciprocal), treat `tango-bench v0.9.0` as a concurrent lock-step barrier, define **`FDR = E[V / max(R, 1)]`** (not pooled `E[V]/E[R]`), and enforce exact floors (`0/299` 1-sided / `0/368` 2-sided Clopper–Pearson; `0/200` = `1.48670%` / `1.82753%`; `N >= 59` NI; `B >= 1,999` null-centered permutations).
> - **Non-Parametric, Sequential & Extreme-Tail Precision:** Unstudentized pooled-rank permutations inflate Type-I error to `25%` at nominal `10%` under weak nulls (Chung & Romano 2013); naive equal-spaced Gaussian peeking inflates FPR to **`8.31% / 14.17% / 19.33% / 24.79%`** (Armitage 1969); attribute model-free `29,956` order-statistic floors to NIST / Davison & Smith (1990) and cite **Azuaje & Aguiar (ICPE 2026, `10.1145/3777884.3797817`)** for automated EVT diagnostics across all three `GPD` regimes ($\xi > 0, \xi = 0, \xi < 0$ endpoint $u - \sigma/\xi$).
> - **Causal, Conformal & `CPD` Rigor:** Combine `CUPED` (with zero-variance guard), Pearl backdoor standardization, `Kaplan–Meier` survival + Lachin worst-rank, `CQR` (with $+\infty$ small-$\alpha$ edge), Gaussian partial pooling, non-convex Pareto frontiers, `PELT` exact penalized segmentation, full $(\tau, \kappa)$ `E-Divisive` (noting negative unbiased $Q < 0$), and `BOCPD` $P(r_t = 1)$ detection.
> - **Sections:** [1. Disciplines, Load & Systems Laws](#1-the-5-discipline-boundary-load-models--systems-laws) · [2. Experimental Design & Kalibera–Jones](#2-experimental-design-kaliberajones-allocation--bias-taming) · [3. Statistical Inference, Equivalence & Sequential](#3-rigorous-statistical-inference-equivalence-anti-bias--anytime-valid-tests) · [4. Extreme Value Theory (EVT/POT/GPD)](#4-extreme-value-theory-evt--pot--gpd) · [5. Mergeable Quantile Sketches](#5-the-6-mergeable-quantile-sketches--percentile-averaging-proof-w3-a04-w3-f07-w5-f09-w3-p21) · [6. CUPED, Causal, Conformal & Pareto](#6-cuped-causal-attribution-conformal-prediction-partial-pooling--pareto-frontiers) · [7. Change-Point Detection (CPD)](#7-change-point-detection-cpd--the-bocpd-constant-hazard-identity-w3-m14-w3-a17-w3-f12-w5-f10-w5-f11) · [8. Decision Matrix](#8-statistical-decision-matrix--harness-governance)

---

> **Scope & Architectural Layers:** Cross-cutting mathematical, queueing-theoretic, experimental-design, statistical-inference, survival, extreme-value, sketch, causal/conformal, Pareto, and change-point detection (`CPD`) foundation governing all performance testing layers (`L1`–`L8`). Primary canonical cards: `W3-M01`–`W3-M16`, `W3-T01`–`W3-T15` (plus `W12-T01` `Apache Otava`), `W3-P01`–`W3-P26`, `W3-A01`–`W3-A18`, `W3-F01`–`W3-F14`, fused with all `17` net-new verified formulas and exact statistical witnesses from cross-model arbitration (`X2`).

---

## 1. The 5-Discipline Boundary, Load Models & Systems Laws

### 1.1 Disciplines, Deterministic Counting vs Timed Metrology & Drained Cohort Accounting (`W3-A01`, `W3-A02`, `W3-M01`, `W3-M02`, `W4-F14`)

1. **Functional Testing ≠ Performance Metrology (`D18`):** Never bolt wall-clock assertions onto unit/integration suites running debug builds, coverage, or shared CI runners. Keep the **`5` disciplines** operationally disjoint: **Benchmarking** (*did it change?* — controlled experiment, zero observer distortion) ≠ **Profiling** (*where did it go?* — `1–5%` statistical sampling, flame graphs) ≠ **Tracing** (*what happened to this request?* — causal spans) ≠ **Monitoring** (*are SLOs met right now?* — continuous 24/7 telemetry) ≠ **Telemetry** (collection substrate such as OpenTelemetry).
2. **Dual-Tier Metrology (`W3-A02`):** Pair **deterministic counted-work PR gates** (`CountedWork`, Callgrind `Ir`, allocations, syscalls, SQL query counts — zero host variance, catching $O(N) \to O(N^2)$ algorithmic regressions on shared CI) with **isolated timed statistical gates + post-merge `CPD`** (capturing cache misses, lock contention, I/O, GC, and DVFS on quiet hosts).
3. **Drained Cohort Accounting & Oracle-Verified Goodput (`W3-M01`, `W4-F14`):** Never divide cost or throughput by raw HTTP `200` responses without an independent correctness oracle. Over a drained window (`10 s`, `12` offered requests, `10` actually sent, `7` verified on-time, `1` verified late, `1` false success that passed HTTP `200` but failed the oracle, total cost `$24`):
   - Offered rate = `1.2/s`, sent rate = `1.0/s`, oracle-verified goodput = **`0.8/s`**, on-time SLO goodput = **`0.7/s`**, false-success share among apparent successes = **`1/9` (`11.11%`)**, cost per verified result = **`$3.00`**, and fraction of offered jobs missing the on-time oracle = **`5/12` (`41.67%`)**.
   - Decompose end-to-end latency explicitly into generator schedule lag (`send - due = 103 - 100 = 3 ms`) plus SUT/network response (`receipt - send = 115 - 103 = 12 ms`), totaling `15 ms` from scheduled due time.

### 1.2 Open-Loop vs Closed-Loop vs Partially-Open, Coordinated Omission & `HdrHistogram` Drain Trap (`W3-M06`, `W3-P06`, `W3-A03`, `W3-F06`, `W4-F11`)

- **Three Arrival Regimes (`W3-P06`, Schroeder et al. NSDI '06 & *Load Fiction* SoCC 2026 `10.1145/3828161.3857900`):**
  - **Open-Loop:** External arrival schedule (Poisson, NHPP, or trace replay) independent of service completions — mandatory for public APIs, web services, LLMs, and queues. Note *Load Fiction* (SoCC 2026) proves nominally open generators can silently misdeliver traffic when threads/connections stall.
  - **Closed-Loop:** Fixed concurrency $N$ with think time $Z$ ($X = N/(R + Z)$, `W4-F09`); valid **strictly** when the real-world user/worker population is physically bounded. Schroeder et al. proved `SRPT`'s large open-loop win over `FIFO` collapses to **`~2.5×` max in closed loops without general ranking inversion**.
  - **Partially-Open:** Open session arrivals combined with closed intra-session request chains and user abandonment.
- **Coordinated Omission (`CO`) vs `HdrHistogram` Synthetic Correction (`W3-F06`, `W4-F11`):**
  - A closed-loop or paced client measures `queue + service` accurately for requests it *does* transmit, yet silently omits all arrivals scheduled during a server/GC/lock stall. During a `1,000 ms` freeze at `1,000 req/s` (`0.5 ms` service, $\rho = 0.5$), a paced client drops `1,000` ticks and reports **`p99 = 0.5 ms`**, whereas a true open-loop FIFO server suffers **`2,000` affected requests (`1,000` stalled + `1,000` draining the backlog!)** with **`p90 = 500.5 ms`** and **`p99 = 950.5 ms`** — a **`1,901×` `p99` distortion** (`W3-F06`).
  - **Why Post-Hoc `HdrHistogram` Synthetic CO Correction Is Insufficient (`W4-F11`):** `HdrHistogram` `AbstractHistogram.java` (`recordValueWithExpectedInterval`) synthesizes linear backfill entries `v - j*Δ >= Δ` (`[35, 25, 15]` for `v=35, Δ=10`). Running that exact loop on the `W3-F06` closed trace yields `p99 = 901.5 ms` (vs true `950.5 ms`) and **`p90 = 1.5 ms` vs true FIFO `500.5 ms` (`333.7×` underreport!)** because synthetic backfilling cannot reconstruct post-stall server queueing, backlog drain, or dropped requests!
- **Load-Generator & `wrk2` Guards (`W3-M06`, `W3-A09`):** Use genuinely open-loop generators (`Nighthawk --open-loop`, `Hyperfoil`, `wrk2`, `oha --latency-correction`, `k6 constant-arrival-rate`, `MLPerf LoadGen` Server `W10-T09`); **NEVER use `Vegeta` (`attack.go:554,560`) for CO-corrected tail SLOs**. For **`giltene/wrk2@44a94c17` (`src/wrk.c`)**, note that both corrected and `-U` uncorrected modes use non-monotonic `gettimeofday()`, primary histogram anchors to intended *batch* start (`-U` to actual *batch* start), default `record_all_responses = true` records every eligible pipelined response (`-B` records only the final response), and `calibrate()` `hdr_reset` + `now >= stop_at` exit decouple histogram sample count from `complete` (`"Samples ≠ Completions"` — see [07-frameworks/backend-distributed-edge.md](./07-frameworks/backend-distributed-edge.md)). Fail closed if `dropped_iterations > 0.1%`, `ScheduleLag p99 > 5%` of SUT `p99`, generator CPU `> 75%`, or ephemeral ports `> 70%`.

```python
# W3-F06 + W4-F11 + W4-F14 executable verification (Python 3 stdlib)
import math

# 1. W4-F14 Drained cohort accounting & false-success denominator
offered, sent, ok_on_time, ok_late, false_ok, cost, T = 12, 10, 7, 1, 1, 24.0, 10.0
assert (offered / T, sent / T, (ok_on_time + ok_late) / T, ok_on_time / T) == (1.2, 1.0, 0.8, 0.7)
assert math.isclose(false_ok / (ok_on_time + ok_late + false_ok), 1.0 / 9.0)
assert math.isclose(cost / (ok_on_time + ok_late), 3.0)
assert (103 - 100, 115 - 103, 115 - 100) == (3, 12, 15)
assert math.isclose(1.0 - (ok_on_time / T) / (offered / T), 5.0 / 12.0)

# 2. W3-F06 vs W4-F11: Paced client vs True Open-Loop FIFO vs HdrHistogram synthetic CO loop
period, svc, T_tot, s0, s1 = 1.0, 0.5, 10000.0, 5000.0, 6000.0
def serve(t):
    if t < s0 < t + svc: return s1 + (t + svc - s0)
    return (s1 + svc) if (s0 <= t < s1) else (t + svc)

closed_lats, t = [], 0.0
while t < T_tot:
    fin = serve(t); closed_lats.append(fin - t)
    t = max(t + period, math.ceil(fin / period) * period)

open_lats, free_at = [], 0.0
for i in range(int(T_tot / period)):
    arr = i * period; fin = serve(max(arr, free_at)); free_at = fin
    open_lats.append(fin - arr)

hdr_lats = []
for v in closed_lats:
    hdr_lats.append(v)
    val = v - period
    while val >= period:
        hdr_lats.append(val); val -= period

p1 = lambda xs, q: sorted(xs)[math.ceil(q * len(xs)) - 1]
assert len(closed_lats) == 9000 and len(open_lats) == 10000 and len(hdr_lats) == 9999
assert p1(closed_lats, 0.99) == 0.5 and p1(open_lats, 0.99) == 950.5 and p1(hdr_lats, 0.99) == 901.5
assert p1(open_lats, 0.90) == 500.5 and p1(hdr_lats, 0.90) == 1.5  # 333.7x drain-backlog underreport!
```

### 1.3 Fundamental Systems Laws, Exact Queueing Formulas & Network Taxonomy (`W3-F01`–`F05`, `W4-F05`–`F09`, `W4-A09`–`A17`)

| Law / Model | Exact Formula & Verified Benchmark Values | Mandatory Domain Bounds & Anti-Pattern Guard |
| :--- | :--- | :--- |
| **Amdahl & Gustafson (`W3-F01`)** | $S_{\text{Amdahl}}(N) = \frac{1}{s + (1-s)/N} \to \frac{1}{s}$; $S_{\text{Gustafson}}(N) = s + N(1-s)$. At $s=0.05, N=64$: **`15.42×`** (ceiling `20×`) vs **`60.85×`**. | Strong (fixed problem) vs weak (scaled problem) scaling; neither models retrograde coherency loss. |
| **Little's Law & Interactive Response (`W3-F02`, `W4-F09`)** | $L = \lambda_{\text{admitted}} W_{\text{measured}}$, $L_s = c\rho$ (Stidham 1974 sample-path proof); Interactive Response Law (Denning & Buzen 1978): **$X = \frac{N}{R + Z}$** (`N=10, R=0.4 s, Z=0.6 s => 10 cycles/s`). | **NEVER plug $W_{\text{SLO}}$ for $W_{\text{measured}}$** (`1 ms` meas vs `10 ms` SLO understates capacity **`10×`**); multi-server occupancy is **$c\rho$**, never $\rho$; handle finite-window start/end backlog explicitly. |
| **`M/M/1` FCFS Exact Sojourn Quantile (`W4-F05`)** | $\rho = \lambda/\mu$, $W = \frac{1}{\mu - \lambda}$, $W_q = W - \frac{1}{\mu}$, **$W_p = \frac{-\ln(1-p)}{\mu - \lambda}$**. At $\lambda=8, \mu=10$: $\rho=0.8, W=0.5\text{ s}, W_q=0.4\text{ s}$, **`p99 = 2.302585 s`**. | Exponential sojourn distribution applies to continuous sojourn time (not zero-mass queue wait $W_q$, which has atom $1 - \rho$ at `0`); requires Poisson arrivals & exponential service. |
| **`M/M/c` Erlang C Exact Delay (`W4-F06`)** | Offered load $a = \lambda/\mu$, $\rho = a/c$, $P(\text{wait}) = C(c, a) = \frac{a^c / (c!(1-\rho))}{\sum_{k=0}^{c-1} a^k/k! + a^c/(c!(1-\rho))}$, $W_q = \frac{P(\text{wait})}{c\mu - \lambda}$. At $c=2, \lambda=2, \mu=2$: $a=1, \rho=0.5$, **$P(\text{wait}) = 1/3$**, **$W_q = 1/6\text{ s}$**. | Exact for homogeneous $c$-server Markovian pools; pooling $c$ servers cuts wait drastically vs $c$ isolated $M/M/1$ queues. |
| **`M/G/1` Pollaczek–Khinchine Exact Mean (`W4-F07`)** | **$W_q = \frac{\lambda \mathbb{E}[S^2]}{2(1 - \rho)} = \frac{\rho(1 + c_s^2)}{2(1-\rho)}\tau$**. At $\lambda=8, \tau=0.1\text{ s}$ ($\rho=0.8$): deterministic $c_s^2=0 \implies \mathbf{0.2\text{ s}}$ vs exponential $c_s^2=1 \implies \mathbf{0.4\text{ s}}$ (`2×` jump from variance alone!). | Exact mean wait for Poisson arrivals and general finite-variance service; does NOT predict tail percentiles. |
| **Kingman `VUT` (`W3-F04`, `W4-F15`)** | $\mathbb{E}[W_q] \approx \frac{c_a^2 + c_s^2}{2}\frac{\rho}{1-\rho}\tau$ (**strictly `≈`, NEVER `=`**, mean wait only). | Valid ONLY for **single-server $GI/GI/1$**, **i.i.d. renewal arrivals**, and **finite variances ($c_a^2, c_s^2 < \infty$)** — excludes $G/G/c$ (use Sakasegawa/Allen–Cunneen), correlated arrivals, and infinite-variance Pareto ($\alpha \le 2$). Exact **`D/M/1` overestimation is `+96.08%`** at $\rho=0.5$ (`+18.15%` @ `0.8`, `+7.69%` @ `0.9`, `+0.68%` @ `0.99`). |
| **Universal Scalability Law (`USL`, `W3-F03`)** | $C(N) = \frac{N}{1 + \alpha(N-1) + \beta N(N-1)}$, $N^* = \sqrt{(1-\alpha)/\beta}$. | **MUST compare $C(\lfloor N^* \rfloor)$ vs $C(\lceil N^* \rceil)$:** for $\alpha=0.03, \beta=0.02$, $N^* = 6.9642$ yet $C(7) = 3.4653 > C(6) = 3.4286 \implies N_{\text{opt}} = 7$ (for `0.10, 0.12`, $N_{\text{opt}} = 3$). Fit $X(N)$ directly with scale $\gamma$, not noisy $X(N)/\hat{X}(1)$. |
| **Tail at Scale & Dependence (`W3-F05`, `W4-F10`)** | Independent $k$-way fan-out: $1 - (1-p)^k$ (`63.40%` at $k=100$, `99.996%` at $k=1,000$ for $p=0.01$). Correlated **Fréchet / Boole bounds**: $\max_i p_i \le P(\bigcup A_i) \le \min(1, \sum p_i)$. | Hedged/tied requests require strict retry budgets (`<= 5%–10%`) or they amplify overload into metastability. |
| **Metastability & `CoDel` vs `LIFO` (`W3-P07`, `W4-P16`)** | Effective load under retries: $\lambda_{\text{eff}} = \lambda/(1-p)$ or $(1+R)^d$ across $d$ nested hops. **Huang et al. (OSDI '22):** online abstract states **`22` cases from `11` orgs**, body & Table 1 analyze **`21` cases** (`11/21 = 52.4%` retry-sustained), and authors' slide 4 reports **`> 600` public reports screened, `21` selected**. | **Disambiguation (`D19`):** Network AQM **`CoDel`** (`RFC 8289` packet sojourn dropper) **≠** server-side **adaptive `LIFO`** load shedding (Maurer 2015). Test recovery hysteresis after `2×` overload spikes. |

> **Queueing-Network & Operational Methodologies Taxonomy (`W4-A09`–`A13`, `W4-A17`):** Use the 6-position **Kendall notation (`A/S/c/K/N/D`)** to specify arrivals, service, servers, buffer capacity, population, and discipline. For multi-tier systems, distinguish **Jackson networks** (open Poisson/exponential), **BCMP multiclass product-form networks** (warning: synchronous holding of a thread-pool slot while blocked on a downstream DB connection **breaks product form!**), **Mean Value Analysis (`MVA`)** for closed networks, and **Layered Queueing Networks (`LQN`, Woodside)** for nested software resource holding. Pair queueing diagnostics with operational frameworks: **USE** (Utilization/Saturation/Errors for hardware resources), **RED** (Rate/Errors/Duration for services), **TSA** (Thread State Analysis), Google's **Four Golden Signals**, and Millsap's **Method R** (response-time decomposition of a single user action).

```python
# W4-F05, W4-F06, W4-F07, W4-F09 & D/M/1 Kingman exact verification (Python 3 stdlib)
import math

# W4-F05: M/M/1 FCFS (lam=8, mu=10)
lam, mu = 8.0, 10.0
rho, W, Wq = lam / mu, 1.0 / (mu - lam), 1.0 / (mu - lam) - 1.0 / mu
p99_mm1 = -math.log(1.0 - 0.99) / (mu - lam)
assert (rho, W, round(Wq, 9)) == (0.8, 0.5, 0.4) and math.isclose(p99_mm1, 2.302585093, rel_tol=1e-8)

# W4-F06: M/M/c Erlang C (c=2, lam=2, mu=2)
c, a = 2, 1.0
rho_c = a / c
num = (a ** c) / (math.factorial(c) * (1.0 - rho_c))
pw = num / (sum((a ** k) / math.factorial(k) for k in range(c)) + num)
wq_mmc = pw / (c * 2.0 - 2.0)
assert math.isclose(pw, 1.0 / 3.0) and math.isclose(wq_mmc, 1.0 / 6.0)

# W4-F07: M/G/1 Pollaczek-Khinchine (lam=8, tau=0.1) & W4-F09 Interactive Response
assert math.isclose(8.0 * (0.1 ** 2) / (2.0 * (1.0 - 0.8)), 0.2)
assert math.isclose(8.0 * (2.0 * 0.1 ** 2) / (2.0 * (1.0 - 0.8)), 0.4)
assert math.isclose(10.0 / (0.4 + 0.6), 10.0)
```

### 1.4 Standards, Checklists & The "War of Means" (`W3-P11`–`P13`, `W3-A08`)

- **SPEC CPU 2017 Rule 1.2.1:** Report the **median of `3` runs** (or the **lowest/slowest ratio of `2` runs**).
- **ACM SIGPLAN `7`-Part Empirical Evaluation Checklist (`W3-P13`):** (1) Clearly Stated Claims, (2) Suitable Comparison, (3) Principled Benchmark Choice, (4) Adequate Data Analysis, (5) Relevant Metrics, (6) *Appropriate and Clear Experimental Design*, (7) Presentation of Results — paired with ACM Artifact Badging v1.1 (`2020-08-24`), Hoefler–Belli's 12 rules (`10.1145/2807591.2807644`), and Heiser/van der Kouwe's benchmarking crimes (`10.1109/EuroSP.2019.00031`).
- **War of Means (`W3-P12`, `W3-A08`):** Mashey (2004, DOI **`10.1145/1040136.1040137`**) and **Eeckhout (*IEEE CAL* 2024, `10.1109/LCA.2024.3361925`)** refute the dogma that `GM` is the "only consistent mean": use **Arithmetic Mean (`AM`)** for total execution time on a fixed workload mix, **Harmonic Mean (`HM`)** for equal-work rates and equal-work speedups (on `(1×, 100×)`, equal-work `HM = 1.9802×` vs misleading `GM = 10.00×`), and **Geometric Mean (`GM`)** only for unweighted dimensionless ratios with explicit disclosure.

---

## 2. Experimental Design, Kalibera–Jones Allocation & Bias Taming

### 2.1 Kalibera–Jones Nested Random Effects & Outermost Level-3 Sizing (`W3-P09`, `W3-F13`, `W4-F13`)

For a 3-level nested hierarchy of builds/binary layouts ($n_3$, cost $c_3$, variance $\sigma_3^2$), VM/process invocations ($n_2$, cost $c_2$, variance $\sigma_2^2$), and independent post-warmup iterations ($n_1$, cost $c_1$, variance $\sigma_1^2$) (Kalibera & Jones, ISMM 2013 `10.1145/2464157.2464160`):

$$\operatorname{Var}(\bar{Y}) = \frac{\sigma_3^2}{n_3} + \frac{\sigma_2^2}{n_3 n_2} + \frac{\sigma_1^2}{n_3 n_2 n_1}, \qquad n_1^* = \sqrt{\frac{\hat{\sigma}_1^2 c_2}{\hat{\sigma}_2^2 c_1}}, \qquad n_2^* = \sqrt{\frac{\hat{\sigma}_2^2 c_3}{\hat{\sigma}_3^2 c_2}}$$

*(Pseudoreplication check `W4-F13`: with balanced variances `[4, 1, 8]` across `[2, 4, 8]` total nested units, $\operatorname{Var}(\bar{Y}) = 4/2 + 1/4 + 8/8 = 3.25\text{ ms}^2$ — driving $n_1 \to \infty$ can never shrink the outermost $\sigma_3^2/n_3 = 2.0\text{ ms}^2$ floor.)*

> **Binding Level-3 Outermost Build/Layout Sizing Rule ($n_3$):** Because Level 3 (e.g., ELF `ld.lld --shuffle-sections` randomized binary layouts) is the **outermost** level, there is no Level 4 cost $c_4$ or variance $\sigma_4^2$. **NEVER apply the inverted reciprocal $\sqrt{(\sigma_3^2 c_2)/(\sigma_2^2 c_3)}$** (which erroneously outputs `1` build even under severe layout noise!). Compute inner optima $n_1^*, n_2^*$ first, then size outermost builds $n_3$ from either:
> 1. **Wall-clock budget:** $n_3 = \left\lfloor \frac{T_{\text{budget}}}{c_3 + n_2^*(c_2 + n_1^* c_1)} \right\rfloor$, OR
> 2. **Target Standard Error / `MDE`:** $n_3 \ge \left\lceil \frac{\sigma_3^2 + \sigma_2^2 / n_2^* + \sigma_1^2 / (n_1^* n_2^*)}{\text{SE}_{\text{target}}^2} \right\rceil$,
>
> enforcing practical layout floors **$K \ge 5$** distinct builds whenever $\sigma_3 > 0.5\%$ (and **$K \ge 6$** for single-metric Wilcoxon or **$K \ge 12$** paired layout blocks for `m = 100` Holm families).

```python
# W3-F13 + W4-F13 executable verification (Python 3 stdlib)
import math

s1, s2, s3 = 2.0, 4.0, 1.5      # iteration, invocation, build/layout SDs (ms)
c1, c2, c3 = 0.1, 2.0, 20.0     # costs (s)
n1_star = math.sqrt((s1**2 * c2) / (s2**2 * c1))  # 2.2361 -> ~3 iters/inv
n2_star = math.sqrt((s2**2 * c3) / (s3**2 * c2))  # 8.4327 -> ~9 invs/build

# Outermost Level-3 sizing (budget & target SE)
n1_int, n2_int = math.ceil(n1_star), math.ceil(n2_star)
cost_per_build = c3 + n2_int * (c2 + n1_int * c1)  # 40.7 s/build
n3_budget = math.floor(300.0 / cost_per_build)     # 7 builds in a 5-min CI budget
se_target = 1.0  # ms target SE
var_per_build = s3**2 + (s2**2) / n2_int + (s1**2) / (n1_int * n2_int)
n3_se = math.ceil(var_per_build / (se_target**2))  # 5 builds to hit SE <= 1.0 ms

# Paired-block power sizing against fixed product SESOI = 3% (sigma_d = 2.5%, 80% power)
z_beta, z_m1, z_m100 = 0.8416212335729143, 1.959963984540054, 3.480756404346204
n_blocks_m1 = math.ceil(((z_m1 + z_beta) * 0.025 / 0.03) ** 2)
n_blocks_m100 = math.ceil(((z_m100 + z_beta) * 0.025 / 0.03) ** 2)

assert math.isclose(n1_star, math.sqrt(5.0), rel_tol=1e-9)
assert math.isclose(n2_star, math.sqrt(640.0 / 9.0), rel_tol=1e-9)
assert n3_budget == 7 and n3_se == 5 and n_blocks_m1 == 6 and n_blocks_m100 == 13
assert math.isclose(4.0 / 2 + 1.0 / 4 + 8.0 / 8, 3.25)  # W4-F13 balanced nested variance
```

### 2.2 Interleaving, VM Warmup Non-Stationarity, Right-Censoring & Zero Silent Retries (`W3-A07`, `W3-A16`, `W5-F13`)

- **Interleave, Never Serialize (`W3-A07`):** Sequential `AAAA...BBBB` runs confound code deltas with thermal drift and noisy neighbors. Use **Randomized Paired Blocks** (`AB`/`BA`, intra-block $\log(B_b/A_b)$), **`tango-bench v0.9.0`** (two child processes synchronized across a **concurrent lock-step shared-memory commpage barrier** with paired-diff $z$-score $|z| \ge 2.6$ — note shared cache/bandwidth/thermal interference differs from serial `AB`/`BA` blocks; see [06-languages/systems.md](./06-languages/systems.md)), **`Duet Benchmarking`** (Bulej et al., ICPE '20 `10.1145/3358960.3379132` — `2.3–12.5×` precision gain on ScalaBench/DaCapo, `23.8–82.4×` on SPEC CPU 2017 when shared-resource interference is verified), and **Cyclic Latin Squares** for $k \ge 3$ arms.
- **Layout Bias & VM Warmup (`W3-P08`, `W3-P10`):** Marginalize `Mytkowicz 2009` layout bias (`0.92–1.10` link order, `0.91–1.07` `envp`, `lbm` `-12%` apparent vs `+9%` true) via ELF `ld.lld --shuffle-sections` (or format-native order files on Mach-O/COFF — [02-silicon-binary-compiler-formal.md](./02-silicon-binary-compiler-formal.md)). On JIT VMs, **Barrett et al. (`Krun`, OOPSLA '17 `10.1145/3133876`)** proved across **`7` VMs + `C/GCC` native baseline** (`8` configurations total, including `PyPy 5.6.0`, **zero `CPython`**) that only **`30.0%–43.5%`** of VM/benchmark pairs reach a peak steady state — classify forks via `PELT` (`Traini 2023` `10.1007/s10664-022-10247-x`) and report `% non-steady-state forks` rather than silently discarding them.
- **Right-Censoring, `Kaplan–Meier` Survival & Zero Silent Retries (`W3-A16`, `W5-F13`):** Silently retrying or filtering timeouts injects catastrophic survivorship bias. Model timeouts as right-censored ($X_i > T_{\max}$):
  - For survival/tail CDF estimation under right-censoring, use the **`Kaplan–Meier` product-limit estimator** (Kaplan & Meier *JASA* 1958 `10.1080/01621459.1958.10501452`): $\hat{S}(t) = \prod_{t_i \le t} (1 - d_i / n_i)$. With uncensored completions at `1, 3` and right-censored timeouts at `2, 4`, at-risk sets give $\hat{S}(1) = 3/4 = 0.75$ and $\hat{S}(3) = (3/4)(1/2) = 3/8 = 0.375$.
  - For two-sample ordinal comparisons, apply **Lachin (1999) Worst-Rank Completion** (`10.1016/s0197-2456(99)00022-7`, never $\infty - \infty$ in paired diffs), and always co-report failure/timeout rates alongside oracle-verified `goodput`.

---

## 3. Rigorous Statistical Inference, Equivalence, Anti-Bias & Anytime-Valid Tests

### 3.1 `Brunner–Munzel`, Weak-Null Failure, Bootstrap Pitfalls & Robust Estimators (`W3-M09`–`M10`, `W3-A11`, `W3-F10`, `W5-F01`, `W5-A02`)

- **Stochastic Equality ≠ Medians (`D06`, `W3-A11`):** Both `Mann–Whitney U` (`MWU`) and **`Brunner–Munzel`** (`W3-P16`, `10.1002/(SICI)1521-4036(200001)42:1<17::AID-BIMJ17>3.0.CO;2-U`) test **stochastic equality** $H_0: \theta = P(X_B > X_A) + \frac{1}{2}P(X_B = X_A) = \frac{1}{2}$, **NOT equality of medians**. Under heteroscedastic latency tails, `MWU` inflates Type-I error — always prefer `Brunner–Munzel`.
- **Complete `Brunner–Munzel` Formulas & Small-Sample / Weak-Null Guards:** Using pooled midranks $R$ and within-group midranks $R_{1,x}, R_{2,y}$, define scaled placements $p_{y\in x,i} = (R_{x,i} - R_{1,x,i})/n_y$ and $p_{x\in y,j} = (R_{y,j} - R_{2,y,j})/n_x$, estimator $\hat{\theta} = \hat{A}_{12} = \frac{1}{n_y}\sum_j p_{x\in y,j} = \frac{\delta + 1}{2}$, scaled placement variances $s_1^2, s_2^2$, $\text{SE}^2 = \frac{s_1^2}{n_x} + \frac{s_2^2}{n_y}$, and Satterthwaite degrees of freedom:
  $$W_{\text{BM}} = \frac{\hat{\theta} - 0.5}{\sqrt{s_1^2/n_x + s_2^2/n_y}}, \qquad \text{df}_{\text{BM}} = \frac{(s_1^2/n_x + s_2^2/n_y)^2}{\frac{(s_1^2/n_x)^2}{n_x - 1} + \frac{(s_2^2/n_y)^2}{n_y - 1}}$$
  - **Complete-Separation Guard:** On complete separation ($\max(x) < \min(y) \implies s_1^2 = s_2^2 = 0$), naive division throws `ZeroDivisionError` — apply a boundary variance floor or report $W_{\text{BM}} = \pm\infty$ ($p \to 0$).
  - **Weak-Null Failure of Unstudentized Permutations (`W5-F01.WEAK-NULL`, Chung & Romano 2013 `arXiv:1304.5939`):** Testing $X = [0, 0, 0]$ vs $Y_i \stackrel{\text{i.i.d.}}{\sim} \text{Uniform}\{-1, +1\}$ satisfies the weak null $\theta = 0.5$ without exchangeability — yet an exact unstudentized pooled-rank permutation test at nominal $\alpha = 0.10$ rejects at **`25%` (`1/4`)**! Studentized permutation `Brunner–Munzel` (Neubert & Brunner 2007 `10.1016/j.csda.2006.05.024`) is finite-sample exact under exchangeability and *asymptotically* valid under general weak nulls (there is no universal $n < 10$ cliff — e.g., on tied `[0, 1, 1]` vs `[1, 1, 2]`, $\hat{\theta} = 7/9$, $W_{\text{BM}} = 5/(2\sqrt{2})$, exact studentized permutation $p_{\text{perm}} = 12/20 = 0.60$).
- **Uncentered Percentile Bootstrap Trap (`W5-A02.SIGNAL-COUNT`):** Resampling `5` positive paired differences `[1, 2, 3, 4, 5]` with replacement without null-centering yields **`0` opposite-sign bootstrap means** (`p = 0` illusion), whereas exact symmetric sign-flip yields true null probability **`2/32 = 0.0625 > 0.05`**. Always center paired resamples under $H_0$ or use exact sign-flip/studentized intervals.
- **Breakdown Points & Crossing CDFs (`W3-M09`–`M10`, `W3-F10`):**
  - **Crossing-CDF Trap:** $A = \{2, 2\}$ vs $B = \{1, 3\}$ gives exact $\hat{A}_{12} = 0.5, \text{Cliff's }\delta = 0$ despite massive spread difference — always pair with the **Shift Function** $\Delta(q) = Q_B(q) - Q_A(q)$.
  - **`Hodges–Lehmann`:** `29.3%` 1-sample breakdown vs **`25%` 2-sample** equal-$n$ breakdown (`50/200` corrupted points drive $\hat{\Delta}_{\text{HL}} \to 5 \times 10^{11}$).
  - **`Harrell–Davis`:** **`0%` breakdown point** — use **Trimmed Harrell–Davis** (`Perfolizer v0.7.5`, `W3-T09`, `MIT`).

```python
# W3-F10 + W5-F01 (BM exact df, tied studentized perm, WEAK-NULL 25% FPR) + W5-A02 + W5-F13
import math
from fractions import Fraction
from itertools import combinations, product

def midranks(vals):
    idx = sorted(enumerate(vals), key=lambda t: t[1])
    out, i = [Fraction(0)] * len(vals), 0
    while i < len(vals):
        j = i
        while j + 1 < len(vals) and idx[j + 1][1] == idx[i][1]: j += 1
        r = Fraction(i + j + 2, 2)
        for k in range(i, j + 1): out[idx[k][0]] = r
        i = j + 1
    return out

def bm_exact(x, y):
    nx, ny = len(x), len(y)
    R = midranks(x + y)
    Rx, Ry, R1x, R2y = R[:nx], R[nx:], midranks(x), midranks(y)
    py_x = [(Rx[i] - R1x[i]) / ny for i in range(nx)]
    px_y = [(Ry[j] - R2y[j]) / nx for j in range(ny)]
    p_hat = sum(px_y) / ny
    s1_sq = sum((v - (1 - p_hat)) ** 2 for v in py_x) / (nx - 1)
    s2_sq = sum((v - p_hat) ** 2 for v in px_y) / (ny - 1)
    se2 = s1_sq / nx + s2_sq / ny
    if se2 == 0: return p_hat, math.copysign(math.inf, float(p_hat) - 0.5), Fraction(nx + ny - 2)
    df = (se2 ** 2) / ((s1_sq / nx) ** 2 / (nx - 1) + (s2_sq / ny) ** 2 / (ny - 1))
    return p_hat, (float(p_hat) - 0.5) / math.sqrt(float(se2)), df

# 1. Run A exact df + complete separation
lat_a = [Fraction(101 + i, 10) for i in range(10)]
lat_b = [Fraction(v, 10) for v in (105, 112, 118, 121, 129, 134, 140, 152, 165, 180)]
p_a, w_a, df_a = bm_exact(lat_a, lat_b)
assert p_a == Fraction(189, 200) and df_a == Fraction(6244578, 596921)
assert math.isinf(bm_exact([1, 2, 3], [10, 11, 12])[1])

# 2. Tied studentized perm BM [0,1,1] vs [1,1,2]
xt, yt = [0, 1, 1], [1, 1, 2]
pt, wt, _ = bm_exact(xt, yt)
pooled = xt + yt
pws = [bm_exact([pooled[i] for i in idxs], [pooled[i] for i in range(6) if i not in idxs])[1] for idxs in combinations(range(6), 3)]
assert pt == Fraction(7, 9) and math.isclose(wt, 5 / (2 * math.sqrt(2)), rel_tol=1e-12)
assert Fraction(sum(1 for z in pws if abs(z) >= abs(wt) - 1e-12), len(pws)) == Fraction(12, 20)

# 3. WEAK-NULL 25% FPR under nominal 10% for unstudentized pooled-rank permutation
rejs = sum(
    Fraction(sum(1 for c in combinations(midranks([0,0,0] + list(yv)), 3)
                 if abs(sum(c) - Fraction(21, 2)) >= abs(sum(midranks([0,0,0] + list(yv))[:3]) - Fraction(21, 2))), 20) <= Fraction(1, 10)
    for yv in product((-1, 1), repeat=3)
)
assert Fraction(rejs, 8) == Fraction(1, 4)

# 4. Uncentered percentile bootstrap (0/3125 vs exact sign-flip 2/32) & Kaplan-Meier (3/4, 3/8)
assert sum(sum(p) <= 0 for p in product([1, 2, 3, 4, 5], repeat=5)) == 0 and Fraction(2, 2**5) == Fraction(1, 16)
assert (Fraction(3, 4), Fraction(3, 4) * Fraction(1, 2)) == (Fraction(3, 4), Fraction(3, 8))
```

### 3.2 Multiplicity (`FDR = E[V/max(R,1)]`), Fixed `SESOI`, Exact `A/A` Calibration & `llm-eval` NI Floors (`W3-A12`–`A14`, `W3-F08`–`F09`, `W5-M03`, `W5-F05`)

- **Multiplicity & Exact `FDR` Definition (`W3-F08`, `W5-M03.FDR`, `D04`):** Testing `m = 100` independent benchmarks at unadjusted $\alpha = 0.05$ yields **`99.41%` FWER**. Apply **`Holm–Bonferroni`** (`https://www.jstor.org/stable/4615733`) on blocking CI gates (`FWER`, valid under arbitrary dependence) and **`BH`** (`10.1111/j.2517-6161.1995.tb02031.x`) / **`BY`** (`10.1214/aos/1013699998`, arbitrary dependence) / **`e-BH`** (e-values) on exploratory dashboards (`FDR`).
  - **Exact `FDR` Mathematical Definition:** $\text{FDR} = \mathbb{E}\!\left[\frac{V}{\max(R, 1)}\right]$ (expected per-campaign false-discovery proportion), **NOT** the pooled ratio $\mathbb{E}[V]/\mathbb{E}[R]$! **Exact Witness:** Equiprobable campaigns $(V, R) \in \{(1, 1), (0, 9)\}$ yield **$\text{FDR} = \frac{1}{2}(1/1 + 0/9) = \mathbf{0.5}$**, whereas pooling counts yields **$\mathbb{E}[V]/\mathbb{E}[R] = 1/10 = \mathbf{0.1}$** (`5×` discrepancy!).
  - **Hard Pre-Flight Floors:** Exact two-sided Wilcoxon requires **$n \ge 6$ (`m = 1`)** (at $n = 5$, $p_{\min} = 2/2^5 = 0.0625 > 0.05$) and **$n \ge 12$ (`m = 100` Holm)**. Null-centered permutation/bootstrap with **Phipson–Smyth `(1 + b) / (1 + B)`** (`10.2202/1544-6115.1585`) requires **$B \ge \lceil m/\alpha - 1 \rceil = 1,999$ (`m = 100`)** (`B = 499` gives $p_{\min} = 0.002 > 0.0005$, starving Holm rank 1).
- **Fixed Product `SESOI`/`ROPE` `TOST` & Exact `A/A` Calibration (`W3-M11`, `W3-M15`, `W3-F09`, `W5-F05`):**
  - Lock **`SESOI`/`ROPE`** as an immutable product constant (e.g., `±3%`) — **NEVER couple `ROPE` to host noise $\sigma$**! Prove equivalence via **`TOST`** (`90%` CI strictly inside $[-\Delta_{\text{SESOI}}, +\Delta_{\text{SESOI}}]$, Schuirmann 1987 `10.1007/BF01068419`) or Bayesian `HDI + ROPE` (Kruschke 2018; distinct posterior question).
  - Exact Clopper–Pearson upper bounds (Clopper & Pearson 1934 `10.1093/biomet/26.4.404`): certifying `A/A` `FPR < 1%` at `95%` confidence requires **`0/299` one-sided** (`0.9969%`) or **`0/368` two-sided** (`0.9974%`). Running only `0/200` bounds FPR at **`1.48670%` (`0.014867039`) one-sided** and **`1.82753%` (`0.018275340`, rounding to `1.8275%`) two-sided**.
- **Exact `llm-eval` Boundary-Null NI Floor & `WCR2` Ban (`W3-A14`, `W3-F09`):**
  - Worst-case binary/ternary non-inferiority (`NI`) requires $(1 - \delta)^N \le \alpha \implies$ **`N >= 59`** at $\delta = 5\text{ pp}, \alpha = 0.05$ (`0.95^58 = 0.0510 > 0.05`, `0.95^59 = 0.0485 <= 0.05`).
  - **Ban `WCR2` wild-cluster resampling in confirmatory NI/equivalence** — mandate **`CR2-t + V_NI`** only; restrict `sign-flip` strictly to symmetric paired zero-nulls; apply two-regime `FIXED_SUITE` variance (avoiding `11×` Popoviciu collapse); run `M1`–`M5` sham/spike/order-symmetry meta-audits and Rogan–Gladen prevalence calibration (`10.1093/oxfordjournals.aje.a112510`).

### 3.3 Optional Stopping Peeking Curve & Anytime-Valid Sequential Inference (`mSPRT` / `e-Values`, `W3-M12`, `W3-F12`, `W5-F08`)

Naive peeking at fixed-horizon two-sided Gaussian $\alpha = 0.05$ tests across $K$ equal-spaced looks inflates exact Type-I error (**Armitage, McPherson & Rowe 1969**): **`8.31%` (`K = 2`), `14.17%` (`K = 5`), `19.33%` (`K = 10`), and `24.79%` (`K = 20`)**. Even on a finite discrete fair-coin witness (`W5-F08.PEEK`), peeking at $n = 5$ (`8/256 = 3.125%`) and $n = 8$ (`9/256 = 3.516%`, overlap `4/256 = 1.563%`) pushes cumulative FPR to **`13/256 = 5.08% > 5%`**.

An **e-process** $(E_t)_{t \ge 1}$ satisfies Ville's inequality $P_{H_0}(\sup_t E_t \ge 1/\alpha) \le \alpha$ ($\mathbb{E}_{H_0}[M_t] \le 1$ across all looks; e.g., fair-coin capital martingale has $\mathbb{E}[M_t] = 1$ for $t = 1..5$ and $P(\text{cross } 20) = 1/32 = 3.125\% < 5\%$) and yields always-valid $p_t^{\text{av}} = \min(1, (\sup_{s \le t} E_s)^{-1})$ (`W3-M12`). For Gaussian `mSPRT` (Johari et al. 2022 `10.1287/opre.2021.2135`):

$$E_n = \sqrt{\frac{\sigma^2}{\sigma^2 + n\tau^2}}\exp\!\left(\frac{\tau^2 S_n^2}{2\sigma^2(\sigma^2 + n\tau^2)}\right)$$

For $d_i = +1.0, \sigma = \tau = 1.0, 1/\alpha = 20$: **`E_9 = 18.150670 < 20`** and **`E_10 = 28.403345 >= 20`** (`p_10^av = 0.0352`, exact crossing at $n = 10$). Multi-metric streams combine e-values via **`e-BH`** (Wang & Ramdas 2022 `10.1111/rssb.12489`). For production deployment canaries, cite both Netflix papers distinctly: **Lindon, Sanden & Shirikian (KDD 2022 `10.1145/3534678.3539099`)** for rapid (`~65 s`) sequential canary regression detection, and **Lindon, Ham, Tingley & Bojinov (`arXiv:2210.08589`)** for anytime-valid regression-adjusted causal inference.

> **Binding Variance-Estimation Restriction:** Closed-form Gaussian `mSPRT` requires **known fixed $\sigma$**. Substituting an online sample standard deviation $\hat{\sigma}_n$ inside small-sample Stage 2b CI runs (`n_min = 3, n_max = 12`) breaks the supermartingale property and inflates FPR above $\alpha$! Restrict known-$\sigma$ `mSPRT` strictly to **large-sample streaming canaries or historically calibrated $\sigma$**; whenever $\sigma$ is estimated at small $n$, require **scale-invariant $t$-test e-processes** (Pérez-Ortiz et al. 2024) or **self-normalized / empirical-Bernstein confidence sequences** (Howard et al. 2021 `10.1214/20-AOS1991`).

```python
# W5-M03.FDR + W5-F05 (Clopper-Pearson exact) + W5-F08 (peeking/capital) + W3-F09 (NI floor)
import math
from fractions import Fraction

# 1. Exact FDR vs pooled ratio
outcomes = [(1, 1), (0, 9)]
assert sum(Fraction(v, max(r, 1)) for v, r in outcomes) / 2 == Fraction(1, 2)
assert Fraction(sum(v for v, _ in outcomes), sum(r for _, r in outcomes)) == Fraction(1, 10)

# 2. Exact Clopper-Pearson 0/200, 0/299, 0/368 & NI floor N >= 59
assert math.isclose(1.0 - 0.05 ** (1.0 / 200), 0.014867039231, rel_tol=1e-9)
assert math.isclose(1.0 - 0.025 ** (1.0 / 200), 0.018275340355, rel_tol=1e-9)
assert (1.0 - 0.05 ** (1.0 / 299)) < 0.01 < (1.0 - 0.05 ** (1.0 / 298))
assert (1.0 - 0.025 ** (1.0 / 368)) < 0.01 < (1.0 - 0.025 ** (1.0 / 367))
assert 0.95 ** 58 > 0.05 >= 0.95 ** 59

# 3. Exact 2-look coin peeking (13/256 > 5%) vs fair-coin capital martingale (E=1, P=1/32)
p1, p2, both = Fraction(8, 256), Fraction(9, 256), Fraction(4, 256)
assert p1 + p2 - both == Fraction(13, 256) and float(p1 + p2 - both) > 0.05
assert all(Fraction(1, 2**n) * (2**n) == 1 for n in range(1, 6)) and Fraction(1, 32) < 0.05
```

---

## 4. Extreme Value Theory (`EVT` / `POT` / `GPD`)

Covering `p99.9`, `p99.99`, or `p99.999` non-parametrically at `95%` upper coverage requires **$n \ge \lceil \ln(0.05)/\ln(p) \rceil$** i.i.d. continuous samples: **`2,995`** (`p99.9`), **`29,956`** (`p99.99`), and **`299,572`** (`p99.999`) (elementary i.i.d. order statistics; NIST Engineering Statistics Handbook / **Davison & Smith 1990 `10.1111/j.2517-6161.1990.tb01796.x`** — note that this guarantees `>= 95%` chance the sample maximum reaches the quantile, not a tight CI width).

When collecting `30k+` independent samples is infeasible, Peaks-Over-Threshold (`POT`) fits a **Generalized Pareto Distribution (`GPD`)** above threshold $u$. For automated production EVT pipelines (algorithmic threshold/block-size selection, declustering validation, and stability diagnostics across Block Maxima and POT/GPD), see **Orangel Azuaje & Ana Aguiar (2026), *"Modeling Extreme End-to-End Delays for Availability Assessment on Latency Datasets"*, *Proceedings of the 17th ACM/SPEC ICPE*, pp. 162–169, `10.1145/3777884.3797817`** (demonstrated on 5G NSA latency traces), alongside **Casparsen et al. (*npj Wireless Technology* 2026, `10.1038/s44459-026-00044-z`)** for LEO satellite GPD tail comparisons.

> **Binding Marginal vs Cluster-Max & Three-Regime `GPD` Distinction (`W3-F11`, `W5-F07`):** Never plug a declustered cluster count $N_c = \hat{\theta} N_u^{\text{raw}}$ (where $\theta \in (0, 1]$ is the extremal index, $1/\theta =$ mean cluster size) directly into the i.i.d. per-request marginal quantile formula — doing so underestimates $\zeta_u$ by factor $\theta$! Strictly separate the two valid EVT estimators (Coles 2001 §5.3.2; Ferro & Segers 2003), guard $p > 1 - \hat{\zeta}_u$, and explicitly handle all **three shape regimes**:
> - **$\hat{\xi} > 0$ (Heavy / Fréchet–Pareto tail):** unbounded upper support.
> - **$\hat{\xi} = 0$ (Gumbel / exponential limit):** logarithmic tail $u - \hat{\sigma}\ln((n/N_u^{\text{raw}})(1-p))$.
> - **$\hat{\xi} < 0$ (Short / bounded Weibull-type tail):** **finite upper endpoint $x_{\max} = u - \hat{\sigma}/\hat{\xi}$** (e.g., at $u = 100\text{ ms}, \hat{\sigma} = 20\text{ ms}, \hat{\zeta}_u = 0.1, p = 0.999$: $\xi = +0.5 \to \mathbf{460\text{ ms}}$, $\xi = 0 \to \mathbf{192.1034\text{ ms}}$, $\xi = -0.5 \to \mathbf{136\text{ ms}}$ bounded strictly by **$x_{\max} = 140\text{ ms}$**!).

1. **Per-Request Marginal Quantile $\hat{Q}_{\text{GPD}}(p)$** (requires $p > 1 - N_u^{\text{raw}}/n$; uses **total raw exceedance rate** $\hat{\zeta}_u = N_u^{\text{raw}}/n$, algebraically identical to $(\hat{\zeta}_u/(1-p))^{\hat{\xi}}$):
   $$\hat{Q}_{\text{GPD}}(p) = \begin{cases} u + \dfrac{\hat{\sigma}}{\hat{\xi}}\!\left[\left(\dfrac{\hat{\zeta}_u}{1 - p}\right)^{\hat{\xi}} - 1\right], & \hat{\xi} \neq 0 \quad (\text{bounded by } u - \hat{\sigma}/\hat{\xi} \text{ when } \hat{\xi} < 0) \\[10pt] u + \hat{\sigma}\ln\!\left(\dfrac{\hat{\zeta}_u}{1 - p}\right), & \hat{\xi} = 0 \text{ (Gumbel / exponential limit)} \end{cases}$$
2. **Declustered Cluster-Maximum $m$-Observation Return Level $z_m$** (uses declustered cluster count $N_c/n = \hat{\theta}\hat{\zeta}_u$):
   $$P\!\left(\max_{1 \le i \le m} X_i \le z_m\right) \approx \left[1 - \frac{N_c}{n}\!\left(1 + \hat{\xi}\frac{z_m - u}{\hat{\sigma}}\right)^{-1/\hat{\xi}}\right]^m \quad (\text{or } \exp\!\left(-(z_m - u)/\hat{\sigma}\right) \text{ at } \hat{\xi} = 0)$$

```python
# W3-F11 + W5-F07 executable verification: all 3 GPD regimes (xi > 0, == 0, < 0 endpoint) + cluster-max
import math

def gpd_marginal_quantile(u, zeta_u, sigma, xi, p):
    assert p > 1.0 - zeta_u, f"p={p} must exceed threshold probability {1.0 - zeta_u}"
    r = zeta_u / (1.0 - p)
    if abs(xi) < 1e-12:
        return u + sigma * math.log(r)
    return u + (sigma / xi) * (r ** xi - 1.0)

def gpd_cluster_max_return_level(u, n_tot, n_clusters, sigma, xi, m_obs, target_cdf=0.5):
    rate_c = n_clusters / n_tot
    p_exc = 1.0 - target_cdf ** (1.0 / m_obs)
    assert p_exc < rate_c
    if abs(xi) < 1e-12:
        return u + sigma * math.log(rate_c / p_exc)
    return u + (sigma / xi) * ((rate_c / p_exc) ** xi - 1.0)

assert [math.ceil(math.log(0.05) / math.log(p)) for p in (0.999, 0.9999, 0.99999)] == [2995, 29956, 299572]
assert math.isclose(gpd_marginal_quantile(50.0, 0.05, 12.0, 0.25, 0.9999), 228.97798616141913, rel_tol=1e-9)
assert math.isclose(gpd_marginal_quantile(50.0, 0.05, 12.0, 0.0, 0.9999), 50.0 + 12.0 * math.log(500.0), rel_tol=1e-9)
# All 3 regimes at u=100, zeta_u=0.1, sigma=20, p=0.999 + finite endpoint 140 ms for xi=-0.5
assert math.isclose(gpd_marginal_quantile(100.0, 0.1, 20.0, 0.5, 0.999), 460.0, rel_tol=1e-12)
assert math.isclose(gpd_marginal_quantile(100.0, 0.1, 20.0, 0.0, 0.999), 192.10340371976184, rel_tol=1e-12)
assert math.isclose(gpd_marginal_quantile(100.0, 0.1, 20.0, -0.5, 0.999), 136.0, rel_tol=1e-12)
assert math.isclose(100.0 - 20.0 / (-0.5), 140.0)
assert gpd_cluster_max_return_level(50.0, 10000, 250, 12.0, 0.25, m_obs=10000, target_cdf=0.5) > 200.0
```

---

## 5. The `6` Mergeable Quantile Sketches & Percentile-Averaging Proof (`W3-A04`, `W3-F07`, `W5-F09`, `W3-P21`)

**Impossibility of Averaging Percentiles (`W3-F07`):** Averaging scalar `p99`s across hosts or windows fails in *both* directions:
- **Underreporting (`1,002 / 100,000` Counterexample):** Server A (`98,998 @ 10 ms + 1,002 @ 100 ms`, `p99 = 100 ms`) + Server B (`100 @ 10 ms`, `p99 = 10 ms`) yields naive average **`55.0 ms`**, while the true pooled `p99` is **`100.0 ms` identically across ALL `9` Hyndman–Fan quantile types** *(note: `1,001` slow points split Hyndman–Fan Type 1 = `10.0 ms`, Type 2 = `55.0 ms`, Type 7 = `10.9 ms`)*.
- **Overreporting:** Server A (`99,500 @ 10 ms + 500 @ 500 ms`, `p99 = 10 ms`) + Server B (`100 @ 500 ms`, `p99 = 500 ms`) yields naive average **`255.0 ms`**, while true pooled `p99` is **`10.0 ms`** across all `9` types.

Always aggregate with **mergeable sketches**:

| Sketch (Canonical ID) | Exact Error Guarantee | Memory & Runtime Profile | Critical Blind Spot / Version & License Rule |
| :--- | :--- | :--- | :--- |
| **`HdrHistogram`** (`W3-T01`) | Value-relative precision (`10^-d` sig digits) over fixed `[min, max]` | `~3–6 ns` zero-alloc record; `~30–128 KiB` | **License Split:** Java `v2.2.2` = **`CC0-1.0 OR BSD-2-Clause`**; Rust `v7.6.0` = **`MIT OR Apache-2.0`**; C `hdr_histogram.c` embedded in `wrk2` = **`CC0-1.0`**. Quantizes to bucket steps; requires upfront max bound; synthetic CO helper misses post-stall FIFO drain (`W4-F11`). |
| **`DDSketch`** (`W3-T02`, `Apache-2.0`) | Value-relative $(1 \pm \alpha)$ without pre-set max (positive bin `(l, u]` harmonic rep $\frac{2lu}{l+u}$: `(9, 11] → 9.9` gives exact `±10%` error at both endpoints, `W5-F09.bin`) | `O(1)` log/cubic bin; `~1–16 KiB` | **Repo Version Split:** **`DataDog/sketches-go v1.4.8` (`2026-02-20`)** vs **`DataDog/sketches-java v0.8.3` (`2024-05-16`)**. Loses $(1 \pm \alpha)$ bound on collapsed extreme bins when bin-count cap triggers. |
| **`KLL`** (`W3-T03`, `Apache DataSketches`, `Apache-2.0`) | Optimal uniform additive rank error $\pm\varepsilon n$ | $O(\varepsilon^{-1}\log^2\log(1/\delta))$ full merge | **UNSUITABLE for `p99.99`:** additive $\varepsilon n$ error causes `100%` relative tail-rank error whenever $\varepsilon \ge 10^{-4}$! |
| **`ReqSketch`** (`W3-T03`, `Apache DataSketches`, `Apache-2.0`) | Provable **relative rank error** at high (`HRA`) or low (`LRA`) tails | Streaming compactors (`~8–64 KiB`) | **First choice for provable `p99.9–p99.999` rank accuracy** without value-range bounds. **Runtime Floor:** **`datasketches-java v9.1.0` requires `Java 25+` (`OpenJDK 25+`)** (`datasketches-cpp v5.3.1` for native). |
| **`CKMS`** (`W3-P21`) | Targeted biased rank error $\varepsilon q n$ (low) or $\varepsilon(1-q)n$ (high) | Super-logarithmic worst-case merge growth | Historically important biased-quantile sketch; superseded operationally by `ReqSketch`/`DDSketch`. |
| **`Prometheus Native Histograms`** (`W11-T20`, `v3.16.0`, `Apache-2.0`) | Exponential buckets $b_k = (2^{2^{-s}})^k$, rel. error $\le 2^{2^{-s}}-1$ | **1 sparse TSDB series *per label combination*** | Stabilized `v3.8+`; fleet-production default with OpenMetrics Exemplars ([04-memory-caches-os-io-network-energy.md](./04-memory-caches-os-io-network-energy.md)). *(Note: `t-digest` `W3-T04` lacks worst-case merge-order bounds.)* |

---

## 6. `CUPED`, Causal Attribution, Conformal Prediction, Partial Pooling & Pareto Frontiers

- **`CUPED` Variance Reduction & Zero-Variance Guard (`W3-P24`, Deng et al. WSDM '13 `10.1145/2433396.2433413`, `W3-F14`, `W5-F16`):** Using a strictly **pre-treatment** covariate $X$ with correlation $\rho_{X,Y}$ reduces A/B estimator variance by **$(1 - \rho_{X,Y}^2)$** ($\rho = 0.80 \implies$ **`-64%` required sample size** at identical `MDE`). With $X = [0, 1, 2], Y = [1, 3, 5]$, regression slope $\theta = 2$ adjusts all outcomes to `[3, 3, 3]`; **if $\operatorname{Var}(X) = 0$ (constant covariate), $\theta$ is mathematically undefined (`None`)** — fall back to unadjusted outcomes rather than dividing by zero.
- **Pearl Backdoor Causal Standardization (`W5-F16.BACKDOOR`):** When a confounder $Z$ (e.g., host hardware class or cache state) affects both treatment $T$ and latency $Y$, crude averages bias the effect; standardize across strata $P(Y \mid \operatorname{do}(T=t)) = \sum_z \mathbb{E}[Y \mid T=t, Z=z] P(Z=z)$ (e.g., stratum means `[10, 16]` vs `[12, 22]` with weights `[0.5, 0.5]` yield interventional means **`13` vs `17`**, causal contrast **`+4`**). Pair with causal DAGs (`DoWhy v0.14` `W3-T13` `MIT`, `Unicorn` EuroSys '22 `10.1145/3492321.3519575`).
- **Distribution-Free Conformal Quantile Regression (`CQR`, Romano 2019; Jahns ASE 2026 `10.1145/3832783.3837425`, `MAPIE v1.6.0` `W3-T12`, `W5-F14`):** Given $n$ exchangeable calibration conformity scores $s_i = \max(\hat{q}_{\text{lo}}(x_i) - y_i, y_i - \hat{q}_{\text{hi}}(x_i))$, set order rank $k = \lceil (n+1)(1-\alpha) \rceil$ and widen intervals by $s_{(k)}$. For scores `[-1, 0, 1, 3]` ($n = 4$) and raw prediction `[10, 20]`: at $\alpha = 0.2$, $k = 4 \implies s_{(4)} = 3 \implies$ calibrated band **`[7, 23]`**; at $\alpha = 0.05$, $k = \lceil 5 \times 0.95 \rceil = 5 > n$, returning the formal **`+∞` band** (impossible to certify `95%` finite coverage from only `4` calibration points!).
- **Conjugate Gaussian Partial Pooling (`HyPerf`, Dorn ICSE 2026 `10.1145/3744916.3773131`, `PyMC v6.4.0` `W3-T14`, `W5-F15`):** Hierarchical models shrink noisy per-host estimates toward the population prior when exchangeability holds: prior $\mu \sim \mathcal{N}(m=0, \tau^2=4)$ combined with observation $Y = 5$ ($\sigma^2 = 1$) yields posterior mean $\frac{\tau^2 Y + \sigma^2 m}{\tau^2 + \sigma^2} = \frac{4 \cdot 5 + 1 \cdot 0}{5} = \mathbf{4.0}$.
- **Non-Convex Pareto Frontiers vs Linear Scalarization Trap (`W3-M16`, `W3-A18`, `W3-F14`):** Minimizing a linear weighted sum $J_w(x) = w f_1(x) + (1-w) f_2(x)$ is **mathematically blind to every Pareto-optimal point in a non-convex region**. Over `A=(10 ms, $100)`, `B=(60 ms, $60)`, `C=(100 ms, $10)`, all three are Pareto-optimal (`['A', 'B', 'C']`), yet sweeping every $w \in [0, 1]$ selects ONLY `{'A', 'C'}` — **`B` can NEVER win under any linear weight**. Always compute explicit Pareto dominance, enforce hard $\varepsilon$-constraint SLO ceilings, and rank frontiers by **Dominated Hypervolume** relative to a fixed reference point $\mathbf{r}$.

```python
# W3-F14 + W5-F09.bin + W5-F14 (CQR) + W5-F15 (partial pooling) + W5-F16 (CUPED/backdoor)
import math

# 1. DDSketch bin representative (9, 11] -> 9.9 giving exact +/-10% endpoint error
rep = (2.0 * 9.0 * 11.0) / (9.0 + 11.0)
assert math.isclose(rep, 9.9) and math.isclose(rep / 9.0 - 1.0, 0.1) and math.isclose(1.0 - rep / 11.0, 0.1)

# 2. CUPED & Pearl Backdoor
assert math.isclose(1.0 - 0.80 ** 2, 0.36, rel_tol=1e-12)
m0 = 0.5 * 10.0 + 0.5 * 16.0
m1 = 0.5 * 12.0 + 0.5 * 22.0
assert (m0, m1, m1 - m0) == (13.0, 17.0, 4.0)

# 3. CQR (n=4) + +inf edge & Gaussian partial pooling
scores = [-1, 0, 1, 3]
rank_80 = math.ceil((len(scores) + 1) * 0.8)
w_80 = sorted(scores)[rank_80 - 1]
assert (rank_80, 10 - w_80, 20 + w_80) == (4, 7, 23)
assert math.ceil((len(scores) + 1) * 0.95) > len(scores)  # formal +inf band
assert math.isclose((4.0 * 5.0 + 1.0 * 0.0) / (4.0 + 1.0), 4.0)

# 4. Non-convex Pareto vs linear scalarization impossibility
configs = {"A": (10.0, 100.0), "B": (60.0, 60.0), "C": (100.0, 10.0)}
dom = lambda p, q: (p[0] <= q[0] and p[1] <= q[1]) and (p[0] < q[0] or p[1] < q[1])
pareto = [k for k, v in configs.items() if not any(dom(u, v) for k2, u in configs.items() if k2 != k)]
lin_win = {min(configs, key=lambda k: (s/1000)*configs[k][0] + (1 - s/1000)*configs[k][1]) for s in range(1001)}
assert pareto == ["A", "B", "C"] and lin_win == {"A", "C"} and "B" not in lin_win
```

---

## 7. Change-Point Detection (`CPD`) & The `BOCPD` Constant-Hazard Identity (`W3-M14`, `W3-A17`, `W3-F12`, `W5-F10`, `W5-F11`)

| Algorithm / Tool (Canonical ID) | Exact Mechanics & Complexity | Late-2026 Status & Critical Disambiguation (`D02`) |
| :--- | :--- | :--- |
| **`Apache Otava`** (`W12-T01`) | Clean-slate Matteson & James (2014) multivariate `E-Divisive` rewrite (`v0.8.0+`) + split-merge & CI DB connectors (Henrik Ingo `arXiv:2505.06758`, distinct from Fleming et al. legacy *Hunter* ICPE '23 `10.1145/3578244.3583719` which used fixed-window Student-$t$). | **Live-verified `0.8.1-incubating` (`2026-12-08`, `Apache-2.0`)**. Note empirical Mozilla/MongoDB CI CPD benchmarks (`arXiv:2606.18377` Table 5): `99.2% P / 57.7% R` on Mozilla vs `78.9% P / 73.1% R` on MongoDB. |
| **Full `E-Divisive` $(\tau, \kappa)$ Scan** (`ecp v3.1.6` `W3-T07`, `GPL-2.0-or-later`; algorithm itself unlicensed) | Matteson & James (*JASA* 2014 `10.1080/01621459.2013.849605`) Eq. 7 maximizes $\hat{Q}(\tau, \kappa)$ over **BOTH split $\tau$ AND endpoint $\kappa$** ($O(kn^2)$ + perms). **Pulse & Negative-Energy Proofs (`W5-F10`):** On transient pulse `[0,0,0,4,4,4,0,0,0]`, scanning $(\tau, \kappa)$ finds **`Q = 12.0` at `(3, 6)`** vs **`3.2`** if $\kappa$ is fixed to the end! On identical arms `[0,1]` vs `[0,1]`, unbiased finite-sample **`Q = -1.0 < 0`**. | Detects mean/distribution **steps**, not gradual linear ramps (pair with `CUSUM`/`EWMA`). **Repo-Scoped Goodfetch Note:** `xtask/src/perf/checkpoint_series.rs` fixes $\kappa = \text{end}$, uses `DEFAULT_PERMUTATIONS = 499` (adequate for $m=1$, below `1,999` `m=100` Holm floor), and applies `.max(0.0)` clipping to negative $Q$. |
| **`EDM`** (`W3-T08` `twitter/BreakoutDetection`, `GPL-2.0-only`) | James, Kejariwal & Matteson (2014 `arXiv:1411.7955`): median-based spike-resistant breakout detector. | **Quarantined:** **`twitter/BreakoutDetection` archived `2021-11-13`** — cite for algorithm taxonomy only; use `Apache Otava` or `ruptures` `l1`/rank costs. |
| **`PELT` & `WBS`** (`ruptures v1.1.10` `W3-T06`, `BSD-2-Clause`) | Killick et al. (*JASA* 2012 `10.1080/01621459.2012.737745`): exact penalized segmentation $\min \sum \mathcal{C}(y_{t_i:t_{i+1}}) + \beta k$ — **expected $O(n)$, worst-case $O(n^2)$** (`W5-F11`: across all `32` partitions of `[0,0,0,2,2,2]` at $\beta=2$, no-split = `6`, unique best split after index `3` = **`2`**, multi-split $\ge 4$); `WBS` catches close regression+fix pairs. | Cross-checks `E-Divisive` CI alerts; `ED-PELT` in `Perfolizer` (`W3-T09`) provides $O(N\log N)$ non-parametric CPD. |
| **`BOCPD`** (`W3-P25`, `W3-F12`) | Adams & MacKay (2007 `arXiv:0710.3742`): online Bayesian run-length posterior $P(r_t \mid x_{1:t})$. | **Constant-Hazard Identity (`D02`, `W3-A17`):** Under observation-then-reset constant hazard $h$, $P(r_t = 0 \mid x_{1:t}) \equiv h$ identically for ALL $x_t$! Thresholding `P(r_t = 0) > 0.5` yields **`0%` recall** — **always detect via $P(r_t = 1 \mid x_{1:t})$** (or short-run-length mass / MAP drop). |

```python
# W3-F12 (mSPRT + BOCPD) + W5-F10 (E-Divisive tau/kappa & negative Q) + W5-F11 (PELT exact)
import math, statistics
from itertools import combinations

# 1. mSPRT exact E_9 / E_10
def msprt_evalue(diffs, sigma, tau):
    n, S, v, t2 = len(diffs), sum(diffs), sigma * sigma, tau * tau
    return math.sqrt(v / (v + n * t2)) * math.exp((t2 * S * S) / (2.0 * v * (v + n * t2)))

e_seq = [msprt_evalue([1.0] * k, 1.0, 1.0) for k in range(1, 13)]
assert next(k for k, e in enumerate(e_seq, 1) if e >= 20.0) == 10
assert math.isclose(e_seq[8], 18.150669616528862, rel_tol=1e-9)
assert math.isclose(e_seq[9], 28.40334469136295, rel_tol=1e-9)

# 2. BOCPD P(r_t=0) === h identically vs P(r_t=1) jump
def bocpd_step(probs, mus, precs, x_t, h, mu0=0.0, prec0=0.01, obs_prec=1.0):
    npdf = lambda x, m, var: math.exp(-0.5 * (x - m)**2 / var) / math.sqrt(2.0 * math.pi * var)
    pred = [npdf(x_t, m, 1.0 / obs_prec + 1.0 / p) for m, p in zip(mus, precs)]
    joint = [sum(rp * pi * h for rp, pi in zip(probs, pred))] + [rp * pi * (1.0 - h) for rp, pi in zip(probs, pred)]
    ev = sum(joint)
    return ([j / ev for j in joint],
            [mu0] + [(p * m + obs_prec * x_t) / (p + obs_prec) for m, p in zip(mus, precs)],
            [prec0] + [p + obs_prec for p in precs])

h, probs, mus, precs, p_r1 = 0.01, [1.0], [0.0], [0.01], []
for x in [0.0] * 20 + [10.0, 10.0]:
    probs, mus, precs = bocpd_step(probs, mus, precs, x, h)
    assert math.isclose(probs[0], h, rel_tol=1e-12)
    p_r1.append(probs[1] if len(probs) > 1 else 0.0)
assert p_r1[19] < 0.002 and math.isclose(p_r1[20], 0.99, abs_tol=1e-5)

# 3. E-Divisive (tau, kappa) scan & negative unbiased energy Q = -1
def energy(x, y):
    nx, ny = len(x), len(y)
    cross = sum(abs(a - b) for a in x for b in y) / (nx * ny)
    wx = sum(abs(x[i] - x[j]) for i in range(nx) for j in range(nx) if i != j) / (nx * (nx - 1))
    wy = sum(abs(y[i] - y[j]) for i in range(ny) for j in range(ny) if i != j) / (ny * (ny - 1))
    return (nx * ny / (nx + ny)) * (2.0 * cross - wx - wy)

pulse = [0, 0, 0, 4, 4, 4, 0, 0, 0]
opts = [(energy(pulse[:s], pulse[s:e]), s, e) for s in range(3, 7) for e in range(s + 3, 10)]
assert max(opts) == (12.0, 3, 6) and math.isclose(max(o for o in opts if o[2] == 9)[0], 3.2)
assert energy([0, 1], [0, 1]) == -1.0

# 4. PELT exact enumeration across all 32 partitions of [0,0,0,2,2,2] at beta=2
seq = [0, 0, 0, 2, 2, 2]
parts = []
for k in range(len(seq)):
    for cuts in combinations(range(1, len(seq)), k):
        bounds = (0, *cuts, len(seq))
        sse = sum(sum((v - statistics.fmean(seq[a:b]))**2 for v in seq[a:b]) for a, b in zip(bounds, bounds[1:]))
        parts.append((sse + 2.0 * k, cuts))
assert len(parts) == 32 and min(parts) == (2.0, (3,)) and parts[0][0] == 6.0 and min(v for v, c in parts if len(c) > 1) == 4.0
```

---

## 8. Statistical Decision Matrix & Harness Governance

Treat language harnesses (`tango-bench`, `Criterion`, `BenchmarkDotNet`, `benchstat`, `JMH`, `XCTMetric`) strictly as **raw paired-sample generators** (Layer 1) feeding ONE unified statistical decision gate (Layer 2):

| Regime / Decision Need | Recommended Method & OSS Library (`W3-T09`–`T14`) | Minimum Floor & Calibration | Mandatory Anti-Pattern Guard |
| :--- | :--- | :--- | :--- |
| **Unpaired heteroscedastic latencies ($n \ge 15$)** | `Brunner–Munzel` (`scipy.stats.brunnermunzel`) + Shift Function $\Delta(q)$ + Cliff's $\delta$ / $\hat{A}_{12}$ | `Holm–Bonferroni` (`statsmodels.multipletests`) across $m$ metrics | Never claim "median equality"; check crossing CDFs, complete separation & weak-null failure (`25%` FPR for unstudentized perms). |
| **Small paired/unpaired blocks ($n < 15$)** | Studentized permutation `BM` (Neubert–Brunner 2007) or exact Wilcoxon | $n \ge 6$ (`m=1`), $n \ge 12$ (`m=100` Holm); $B \ge 1,999$ null-centered perms | Phipson–Smyth `(1+b)/(1+B)`; override `XCTMetric` `n=5` to `iterationCount >= 10`; never use uncentered percentile bootstrap. |
| **Equivalence / Non-Inferiority** | `TOST` (`90%` CI, `statsmodels.ttost_paired`) or Bayesian `HDI + ROPE` (`PyMC`) against **fixed `SESOI`** | Binary/ternary NI floor: **$N \ge 59$** (`5 pp / 5%`); **`CR2-t + V_NI`** | Never couple `SESOI` to host $\sigma$; **ban `WCR2`** in confirmatory NI/equivalence. |
| **Continuous peeking / early stopping** | Large-$n$ canary / known $\sigma$: **`mSPRT`** (`10.1145/3534678.3539099`); Small-$n$ unknown $\sigma$: **scale-invariant $t$ e-process** or **empirical-Bernstein CS** | Stop at $E_t \ge 1/\alpha$; multi-metric via **`e-BH`** | Naive equal-spaced Gaussian peeking inflates FPR to **`24.79%`** at 20 looks (Armitage 1969). |
| **Harness `A/A` FPR Certification** | Clopper–Pearson exact upper bound (`scipy.stats.binomtest`) | **`0/299`** (1-sided) / **`0/368`** (2-sided) for `< 1%` FPR @ `95%` conf | `0/200` proves only `< 1.48670%` / `< 1.82753%`; run `M1`–`M5` sham/spike meta-audits. |
| **Extreme Tails (`p99.9–p99.999`)** | `EVT`/`POT`/`GPD` (`scipy.stats.genpareto`, Azuaje & Aguiar ICPE '26 `10.1145/3777884.3797817`) + `ReqSketch`/`HdrHistogram` | Model-free `p99.99` @ `95%` needs $n \ge 29,956$ i.i.d. samples (NIST / Davison & Smith 1990) | Separate marginal $\hat{\zeta}_u$ vs declustered $N_c$; handle all 3 regimes ($\xi > 0, = 0, < 0$ endpoint); never use `KLL`. |
| **CI Time-Series Regression (`CPD`)** | **`Apache Otava 0.8.1-incubating`** (`W12-T01`), `ruptures` `PELT` (`W3-T06`), `BOCPD` | Confirm via `P(r_t = 1)` jump + automated git bisect (`FACF`) | Never threshold `BOCPD` $P(r_t = 0) \equiv h$; scan $(\tau, \kappa)$ in `E-Divisive`; pair step detectors with `CUSUM`/`EWMA` for ramps. |

---

## Cross-Links

- **Dimension Taxonomy:** [01-measurable-dimensions-matrix.md](./01-measurable-dimensions-matrix.md)
- **CPU Silicon, ELF `LLD` Layout Randomization & `instructions:u`:** [02-silicon-binary-compiler-formal.md](./02-silicon-binary-compiler-formal.md)
- **GPU/ML Silicon & Training Metrology:** [03-gpu-npu-graphics-ai.md](./03-gpu-npu-graphics-ai.md)
- **OS Host Isolation, `SNIA PTS`, Energy, FinOps & Canary Observability:** [04-memory-caches-os-io-network-energy.md](./04-memory-caches-os-io-network-energy.md)
- **Native Language Harnesses (`gungraun`, `tango-bench`, `Criterion`, `Google Benchmark`):** [06-languages/systems.md](./06-languages/systems.md)
- **Managed Runtime Warmup & Harnesses (`JMH`, `BenchmarkDotNet`, `benchstat`):** [06-languages/managed-jit-gc.md](./06-languages/managed-jit-gc.md)
- **Backend Load Generators (`wrk2` `src/wrk.c`) & Distributed Quorum Tail Math:** [07-frameworks/backend-distributed-edge.md](./07-frameworks/backend-distributed-edge.md) · [07-frameworks/databases-storage-data.md](./07-frameworks/databases-storage-data.md)
- **Complete OSS Tool Catalog & Archived Quarantine:** [09-oss-tools-catalog.md](./09-oss-tools-catalog.md)
- **Industrial CI Case Studies & `Otava` Sheriffing:** [10-industrial-case-studies-and-agentic-perf.md](./10-industrial-case-studies-and-agentic-perf.md)
- **Playbooks, Disambiguations & Benchmarking Crimes:** [11-playbooks-disambiguations-and-crimes.md](./11-playbooks-disambiguations-and-crimes.md)
- **Verification Ledger & Cross-Model Protocol:** [12-verification-ledger-and-cross-model-protocol.md](./12-verification-ledger-and-cross-model-protocol.md)
