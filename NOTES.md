# Open decisions

Reply with the numbers you want changed; the rest go with the **bold** option.

## Cache warming

From the providers' docs:
- Anthropic: 5 min by default, and each hit restarts it; a 1 h cache costs 2× to write instead of 1.25×. Each profile picks it with `cache_ttl: 5m | 1h` (Claude only; default `1h`).
- OpenAI: 30 min on GPT-5.6 and later (a 12 h option exists); older models keep about 5–10 min, or 24 h by default unless the org has Zero Data Retention.
- DeepSeek: no 1 h figure; entries live "a few hours to a few days", so warming never pays.
- lh already times refreshes from each profile's cache lifetime (at 90% of it) and warms only when the expected saving beats the refresh's cost. Small contexts never qualify, so agents don't waste money.

| # | Question | Options |
|---|---|---|
| 1 | Where `cache_warming` is set | **per profile**, the file's value as the default / globally only |
| 2 | Mode names | **`off` / `turn` / `idle`** (`streaming` becomes `turn`) / keep `streaming` |
| 3 | The fixed windows (1 h in a turn, 30 min idle) that stop warming while it still pays; they keep `idle` from ever firing with a 1 h cache | **delete; the spend cap bounds it** / keep |
| 4 | A parent waiting on its children | **keeps warming**, since its next request is certain / pauses, as now |
| 5 | An idle child between its parent's follow-ups | **warms if its profile says `idle` and the parent's session is open** / never |
| 6 | Cache lifetimes for OpenAI, OpenRouter and others | **per profile, `prompt_cache: {short: 1800}`**, as now / built in |

A filter parent over a worker child: give the parent `turn` and the worker `idle`.

## Size

Done: tests −15k lines, shipped −0.5k. Studies found only ~3% more removable by design.

| # | Question | Options |
|---|---|---|
| 7 | rustfmt `max_width = 120` + `use_small_heuristics = "Max"`: ~−19% lines, same code | **adopt** / only `Max` at width 100 (~−12%) / keep |
| 8 | The TUI and the browser differ: the TUI's own turn settings win over another view's; another view's edit makes the TUI reload; a run's end shows from memory, not the log | **one behavior, the TUI's**, read through one shared path (~−300 lines) / keep both |
| 9 | Let the runtime serve the browser itself (drop `lh serve`'s hop) | **no**: saves ~200 lines, puts an HTTP parser in the process holding keys / yes |
