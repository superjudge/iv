# 06: Collapsible sidebar directory tree and quick Shoot jump

**What to build:** Replace the flat `rel_path` list under each **Library Root** in the sidebar with a collapsible directory tree (**Library Root** → intermediate grouping directories → leaf **Shoots**) managed in **UI Session**, with Vi tree navigation, expandable `[offline]` **Library Roots**, and a quick fuzzy filter/jump over **Shoot** paths, dates, and names.

**Blocked by:** None (can start immediately)

**Status:** ready-for-agent

- [ ] The sidebar renders each configured **Library Root** as a top-level tree node expanding through intermediate directory levels derived from each shoot's `rel_path` (e.g., `2020/`, `2021/`, `2026/`) down to leaf **Shoots** showing `<unhandled> / <kept>` counts.
- [ ] Online **Library Roots** start expanded one level (showing top-level grouping directories); `[offline]` **Library Roots** start collapsed and dimmed with an `[offline]` badge, yet remain expandable and navigable.
- [ ] Vi navigation in the focused sidebar supports `j`/`k` across visible rows, `Enter`/`l` to expand a collapsed node or open a leaf **Shoot** (`Enter` hides the sidebar and `l` keeps it open, matching existing behavior), and `h` to collapse an expanded node or jump to its parent.
- [ ] Selecting an offline **Shoot** displays a clear read-only notice naming which **Library Root** is disconnected (ready to be upgraded to cached preview browsing by Ticket 07).
- [ ] A quick fuzzy filter/jump lets users narrow and jump directly to any **Shoot** by path, date, or name across online and offline **Library Roots**.
- [ ] Pure **UI Session** and sidebar rendering tests cover tree building, expand/collapse state, Vi navigation, fuzzy jump, and offline node interaction, and `just verify` passes.
