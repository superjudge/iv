# `iv` Backlog

- **Original-image immutability & crash-safety audit (`CR-0003` candidate):** Dedicated review and hardening verifying that original camera files (JPEGs + paired RAWs) can never be corrupted or lost across decode/EXIF reads, `execute_shoot` folder moves (`selected/`, `rejected/`, `trash/`), cross-device `copy_atomic_then_remove`, filename collision handling, directory fsyncs, pre-existing symlinks under `exported/`, and mid-execute crash recovery.
- **Deep UI sub-controller architecture (Approach C — future discussion):** Revisit and discuss decomposing `IvApp` into independent `Sidebar`, `Execute`, `Histogram`, and `ShootSession` controllers with explicit message/command boundaries (deferred from `CR-0002`).
- **Command palette & runtime `:map` (follow-up):** Optional interactive fuzzy command palette and runtime `:map` / `:unmap` commands on top of the unified command registry.
