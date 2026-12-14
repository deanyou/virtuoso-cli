# Read the active cellview in one Bridge request

Run from this skill directory with vcli on PATH.

```sh
python3 -m vgui_runner.bridge_batch --session eda-1 --cellview myLib top layout instances nets net:VDD instance:M0
```

Supply 1–32 queries. Counts accept instances, nets, terminals and shapes.
Existence checks accept net:NAME or instance:NAME with 1–96 characters
from `[A-Za-z0-9_!<>.+:/-]`. Duplicate queries retain their positions.
The shared --timeout defaults to 30 seconds (1–300), plus two seconds
for process overhead. No retries. Only the active edit cellview is queried.

Exit 0 returns JSON results in input order with numeric counts or boolean
existence values. Exit 1 indicates partial results with read_failed on failed
items. Exit 2 rejects the batch on transport errors, Bridge errors, missing
or mismatched cellview, malformed responses or invalid arguments.
