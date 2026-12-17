# LMP3 capability bits

Peers advertise a 64-bit capability mask in `__americasm:lmp3:hello` and `ack`.
The list below is taken from `crates/americasm-proto/src/lmp3.rs`.

| Bit | Name | State |
| --- | --- | --- |
| 0 | DELTA_BITPACK | Implemented |
| 1 | QUANTIZED_QUAT | Burned (2.0.0 advertised it, never used) |
| 2 | OWNERSHIP_EPOCH | Burned |
| 3 | VOICE_DSP_META | Burned |
| 4 | SCOPE_EVENTS | Implemented |
| 5 | ZSTD_FRAMES | Burned |
| 6 | COMBAT_SYNC | Implemented |
| 7 | INSTANCE_STATE | Implemented |
| 8 | PRESENTATION_SYNC | Implemented |
| 9 | V3_SCOPED_STATE_BAGS | Implemented |
| 10 | V3_OWNERSHIP_EPOCH | Implemented |
| 11 | V3_ENTITY_SPAWN_ACK | Implemented |
| 12 | V3_VEHICLE_EXTENDED | Implemented |
| 13 | V3_BINARY_ENTITIES | Advertised, not acted on |
| 14 | V3_COMBAT_EXTENDED | Advertised, not acted on |
| 15 | V3_ZSTD_RELIABLE | Advertised, not acted on |
| 16 | V3_VOICE_DSP_META | Advertised, not acted on |
| 17 | V3_VEHICLE_TIMESTAMP | Implemented |
| 18 | V3_SHARED_NPCS | Implemented |
| 19 | V4_APPEARANCE_EXT | Implemented |
| 20 | V4_FACETS | Implemented |
| 21 to 47 | Free | Next AmericasM features, allocated in order |
| 48 to 63 | Forks | Never used by AmericasM itself |

Rules:

- A burned bit is never reused.
- A new bit joins `IMPLEMENTED` only in the release where it changes behaviour.
- Sync bits belong to the sync owner; ask before allocating one.
