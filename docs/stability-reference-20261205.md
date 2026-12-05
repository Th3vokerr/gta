# Repeated device loss and JustCity reference

The later Test 59 run used the repaired executable (its recorded SHA256
starts `168039A3`), with Mem Reduct and frame generation off. It still lost
the device after about eight minutes. The swap-chain regression repair is
therefore not evidence that the title's original crash was resolved.

The last memory reports show 5,722 MiB of host copies, 21,660 MiB process
commit, 5,246 MiB local usage against a 5,152 MiB budget, and 7,349 MiB
shared GPU memory. The process memory scan found 481 MiB free physical RAM.
The sweep reported 4,392 MiB of window backing and 691 MiB of buffer backing
retained by additional Arc owners. These figures demonstrate pressure and
retention; they do not identify the first invalid GPU operation.

The first latched allocation failure was shared backing. Upload creation
then continued printing removed-device failures for 256 KiB allocations.
The follow-up guard stops those upload calls as well, preserves the first
removal reason without taking submission/allocation locks, and keeps OOM
fallbacks distinct. This is failure containment and diagnostics, not a
claim to prevent the original removal.

Validation of this containment change: the isolated synthetic device-loss
test passed 1,024 iterations through ordinary upload, write-back upload,
shared backing, read-back, mapped-local and UAV buffer entry points. All
six allocation counters remained unchanged and the original HRESULT was
returned by fallible upload calls. No actual GPU reset was requested. The
separate fatal-error/OOM classification test passed too. These checks use
the diagnostic unit-test executable; the preserved gameplay executable
has not been rebuilt with this follow-up containment change.

## Reference examined

[JustCity](https://github.com/JustNowaa/JustCity), commit
`94454762fff27fc122212af75cf551e9293755ed`, was downloaded separately at the
user's request. It is a Darner derivative, GPL-3.0-or-later. Its source and
binary remain in a separate reference checkout/build directory. Nothing
from that checkout, its fixtures or its binaries is being republished here.
The existing separate Darner checkout has local edits and was not modified.

The README reports 18–27 FPS on an RTX 4050 Laptop with frame generation
off, a 720p scene and medium textures. That machine has an i5-13500H and
32 GB RAM, so it is not a matching measurement for this 16 GB laptop.
The higher on-screen FPS with frame generation and the lower 540p scene
are separate conditions. No published figure establishes this user's FPS.

Relevant differences are substantive:

- `pagebuf.rs` mode 4 uses reserved buffers with physical tiles allocated
  where needed, CPU writes into system-memory tiles, and selected hot tiles
  on the card. This differs from this older fork's whole shared buffers
  and its limited, immutable hole-based sparse-window path.
- `hotpages.rs` manages whole heap release with budget hysteresis. Its
  texture-starvation response yields local memory when parked textures
  cannot get shared memory either.
- `play.rs` deliberately excludes `UAV_FOLD` after recorded command-list
  failures. The failing Victory profile had that optimisation enabled.
  This is a compatibility risk, not proof it caused this removal.
- JustCity's default menu enables frame generation. A comparison here
  must explicitly disable it and use an isolated settings directory.

The reference is being built offline using cached Rust dependencies. Its
page/tile and present/resize tests must be reviewed before offering a
gameplay launcher. The planned stability profile uses Series S, a 720p
scene, medium textures, no frame generation, no render-target aliasing,
no UAV folding, and a local-memory reserve. The texture budget/soft limit
remain 1,800/1,024 MiB. Original saves will be preserved separately from
the reference's writable save copy.

The user has now prioritised stability over identical graphics quality,
while asking to avoid excessive quality reduction. No title was launched
by the agent. A reference build, a passing synthetic test, or a profile
change alone does not verify gameplay stability or FPS.
