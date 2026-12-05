# Working baseline

This repository starts from the local Victory sources used for the restored
Test 58 (the executable was the verified Test 57 build). Original licences
and attribution are retained. Game files, saves, caches, SDKs, executables
and private BCPack tables are not distributed here.

Before building, supply your existing private format table outside this
repository:

```powershell
$env:VICTORY_BCPACK_TABLES = 'D:\private\bcpack-tables.bin'
cargo build --release -p victory --locked
```

The build copies those exact bytes into ignored build output. It does not
change the decoder or replace textures with placeholders.

Performance work must report a baseline, workload, hardware, correctness
checks and repeated measurements. A 5–10x improvement is a target for an
identified code path, not a measured result or a game-FPS prediction.
Do not launch a title for these benchmarks. Preserve the working runtime
and its caches outside the repository.
