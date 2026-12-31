# Alarm indexes from workerd

The files below an App's `system/alarms/` that workerd 1.20261229.1 wrote. `src/layout/tests/back.rs` replays them.

They come from a throwaway test on the harness: an organismd with `Workerd::Next` ran one Worker whose Durable Objects set, move, clear and fire alarms.

- `stopped`: 90 alarms set, 36 of them moved and 18 cleared, three on objects without a name, 12 more fired, then four changes after the last snapshot and a clean stop.
- `killed`: the same App started again, more alarms set from three threads, and organismd ended with SIGKILL meanwhile.

`expected.json` lists every alarm that `setAlarm` acknowledged and nothing cleared, moved or fired since: the object's id, the time and the object's name. `unsure` would name objects whose last call was not answered; there are none.
