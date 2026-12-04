# FastProcMan features in detail

The full behaviour reference. The README has the short version; keep both in step when behaviour changes.

## Processes tab

Name, PID, user, CPU % and memory of every process, read straight from `/proc` (Memory is the process's own private memory, the same number as "Memory" in GNOME System Monitor: resident minus shared, so shared libraries are not counted again in every program, nor in the tree's totals), with the program's icon when one is found (the window opens first and the icons fill in a moment later). Click a column to sort (Memory, descending, by default). Linux cuts process names to 15 characters; scripts are shown under their full name, except other users', which stay cut.

The **Tree** switch (bottom bar, saved in `settings.toml`) shows each process under its parent, grouped by application like Mission Center (Settings → "Group the tree by application", on by default; off gives one plain tree):

- Programs with a visible `.desktop` launcher get a bold row named after it (collapsed at first, with the CPU and memory of the whole group), and everything else is under **Processes** (open).
- A program started from another one (Code from Files) is its own application, not part of the first.
- Group rows are not processes: Quit, Force quit, Properties and the menu do nothing on them.
- A Flatpak app's `bwrap` helper lands in Processes.
- A program a Flatpak app starts outside its sandbox (Mission Center's backend, this app's own copy) counts in that app's group and totals, as long as it runs from the app's own files. One that runs a system program outside the sandbox cannot be traced back and stays in Processes.
- Inside a group everything starts expanded. A collapsed row shows the CPU and memory of itself plus everything under it.
- `Left` and `Right` close and open the selected row. **Expand all** and **Collapse all** (in the bottom bar, in tree mode) do the whole tree.
- A filter shows the matches with their parents.

Just start typing to filter by name or PID (`Ctrl+F` also focuses the box); `Esc` clears the filter; `Up` and `Down` move through the list, even from the filter box; `PageUp` and `PageDown` move a page at a time; `Alt+Enter` opens the Properties of the selected process.

## Right-click a process

The `Menu` key or `Shift+F10` opens the same menu for the selected row.

- **Quit…** (asks the program to close, SIGTERM, `Delete`, also the **Quit process…** button in the bottom bar; with the tree on, only when the window is wide enough (the default 860 px is)) and **Force quit…** (stops it at once, SIGKILL, `Shift+Delete`; for a program that does not respond) always ask for confirmation first (the Force quit button there is red). Your own processes are signalled directly; for other users' processes the app falls back to `pkexec`, so polkit asks for the password (the prompt is cancelled after 60 seconds). The process is checked again right before the signal (before the password prompt, for other users' processes), so a re-sorted table or a reused PID does not kill the wrong one. PID 1 and FastProcMan itself are refused.
- **Children:** when the process has children, the confirmation shows "Also include its N child processes", ticked each time (`Space` flips it). Quit and Force quit then signal the process and everything under it in one go, parent first so a program that restarts workers (`xargs`, `make`) is gone before they are signalled; one password prompt covers all of them (if you dismiss it after your own processes were already signalled, the status line says so). Untick it to end only that process. The list is read from `/proc` at the moment you confirm; PID 1 and FastProcMan itself are never in it, and a child started after that moment is missed.
- **Suspend / Resume** (SIGSTOP / SIGCONT).
- **Priority:** very high (-10), high (-5), normal (0), low (5) or very low (19). It applies to every thread of the process. Raising the priority needs `pkexec`; if you dismiss that prompt after some threads already changed, the status line says only part of the program did.
- **Properties:** parent PID, state, threads, priority, running time, memory, resident memory, shared memory, virtual memory, disk read and written since start, program, command line and working folder (selectable text). What the system hides from you, for example another user's program path, shows as "Unavailable". The values update while it is open; `Up`, `Down`, `PageUp` and `PageDown` scroll it, and `Esc` closes it.

## Suspicious processes

The **Warning** column flags:

- a program that was deleted from disk while running (not under `/usr`, `/opt`, `/snap`, `/app`),
- one running from `/tmp`, `/var/tmp` or `/dev/shm`,
- one whose name differs from its program.

**Suspicious only** filters on the first two; the name check is shown but not filtered on, because Firefox, Electron and similar apps rename their child processes. The first two are red in the table, and a collapsed row or closed app group in tree mode shows the one hidden inside it; **Properties** explains the flag in one sentence. Programs of other users cannot be inspected, so they are never flagged. It is a hint, not a malware detector. With the switch on and nothing flagged, the list says "No suspicious processes".

## Slowdown warning

A banner above the tabs warns before the system freezes.

- **Amber** when less than 20% of the memory is available ("opening another big app may freeze the system": the desktop still responds).
- **Red** when less than 10% is left or the kernel reports that tasks are stalling (pressure stall information, `/proc/pressure`, 10 s average: memory above 10%, disk above 20%, CPU above 60%).
- Those six numbers are the defaults; **Preferences → Slowdown warning** changes them (see below).
- One button per likely cause, up to three: the biggest memory users, processes waiting on the disk (state `D`) or the busiest processes (using at least 50% of a core). Those rows are amber in the table. Click a button to select that process on the Processes tab, then `Delete` to end it (it still asks first).
- Nothing is ended automatically, and a machine that is already frozen cannot show it: use `earlyoom` or `systemd-oomd` for that. Needs a kernel with PSI (5.2+); without it there is no warning.

## Preferences

The gear at the right end of the tabs, or `Ctrl+,`; **About** is a button inside it. `Tab` moves through its controls, `Esc` closes it.

- **CPU % of the whole machine.** Off by default: the CPU % of a process is per core, as in `top` (100 = one core, so a busy process can pass 100). On: 100 = all cores together. Saved as `cpu_whole_machine` in `settings.toml`. The CPU graph is always the whole machine.
- **Slowdown warning.** Six numbers: free memory under 20% (amber) and under 10% (red); memory stall above 10%, disk stall above 20%, CPU stall above 60% (all red); and the CPU a process must use to be blamed (50 = half a core, always per core). They apply on the next refresh and **Reset warnings** restores these defaults. Saved in the `[alerts]` table of `settings.toml` (`mem_watch_pct`, `mem_danger_pct`, `psi_mem`, `psi_io`, `psi_cpu`, `cpu_culprit_min`); each value is kept in range, and a danger limit above the watch limit counts as the watch limit. The CPU warning also shows in amber when the whole machine stays at 95% or more for 3 samples in a row (a load that just fills the cores queues little, so the stall figure stays low). It names the job at the top of the busy tree (`make` or `cargo`, not each worker, never a shell, terminal or session) with the CPU of everything under it. When workers were folded into it the button reads `cargo + 4 (249%)` and those workers are drawn amber in the list with it (a parent with two or more busy children of one program counts as their job, also when a tool without job control put everything in one process group). End still offers "Also include its N child processes", on by default, so one End stops the whole build. A higher stall limit or CPU floor warns less; a higher free-memory limit warns more.
- **Language:** follows the system or picks English or Brazilian Portuguese, and applies at once. Decimals follow it (`2.25 GB`, `2,25 GB`).
- The window's size, position and maximized state are remembered too (position is ignored on Wayland).

## Graphs tab

The last 60 samples (one minute at the default 1 s), refreshed every 1 (default), 2 or 5 seconds (**Refresh** at the bottom), in cards that scroll when they do not fit:

- **CPU** (the whole machine in colour, and each logical core's current load as numbers under the title, each over a small bar: `1: 17%  2: 50% …`, at most four rows),
- **Memory** (with a swap line and its own figures when the system has swap; a small pie beside the memory figure, and one beside the swap figure, shows how full each is, in the colour of its line),
- **Network** (download/upload),
- one **GPU** card per graphics card (processing, video encode, video decode and video memory),
- one **Disk** card per physical disk (read/write).

Network and disks count physical devices only. The GPU card needs the NVIDIA driver (read through its `libnvidia-ml.so.1`, loaded only if present) an AMD card (sysfs; no encode/decode figures) or Intel graphics (i915 or xe: processing, one video encode/decode figure (video percentages are written in the legend) and, on integrated cards, the memory taken from the system's, all summed over the processes, so those of other users are not counted); without any of them there is no GPU card.

## Services tab

The system's systemd services with the process table's columns (Name, PID, User, CPU %, Memory) plus **Status** (Running, Exited for a finished oneshot, Failed, Stopped) and **Startup** (Enabled, Disabled, Static, Masked). A service waiting to be restarted after a crash shows as Failed and can still be stopped; one that is starting, reloading or stopping shows as Running.

- PID, CPU and memory are the sums over the service's cgroup (blank when it has no process).
- Just start typing to filter by name, and pick a **Status** (Running / Failed / Stopped) and a **Startup** (Enabled / Disabled / Static / Masked) in two separate boxes, which combine. **Failed** with nothing in it says "No failed services".
- **Start**, **Stop** and **Restart** the selected one from the bottom bar. Stop and Restart ask first. The password prompt is polkit's, shown by `systemctl` itself.
- Only system services; user services and enabling/disabling are not supported. The table says "Collecting…" until the first list arrives. The list is read only while the tab is shown. `Ctrl+F` focuses its filter box.

## File systems tab

Mounted file systems on real devices (disks, USB sticks, network shares, FUSE drives), in mount order: **Device**, **Mounted on**, **Type**, **Total**, **Used** and **Free**, the last two with a percentage. Percentages are those of `df` (space reserved for root is left out, so Used + Free can be less than Total). A small meter turns amber from 90 % used. In a window narrower than 760 px, Type and the meter are hidden (a nearly full disk then has an amber warning sign by its Used figure), and the Processes and Services tables hide User (and go back to the default sort if it was sorted by it), so names stay readable.

- In-memory file systems (tmpfs and the like), snap and AppImage images and mounts with no size are not listed. A btrfs partition mounted twice (`/` and `/home`) shows once per mount.
- Nothing is read until the tab is opened; while it is shown the list follows the refresh interval (`findmnt`, given up after 5 s). Read-only: no mounting or unmounting.

## Status line

The result of an action ("Asked … to quit", "Cancelled") shows in the bottom bar for 10 seconds. The notice that the Flatpak could not start on the host comes back after each one.

## Keyboard

Type to filter, `Esc` clear the filter (or close a dialog), `Ctrl+F` filter box, `Up`/`Down` select, `PageUp`/`PageDown` select a page away, `Alt+Enter` properties, `Delete` quit, `Shift+Delete` force quit, `Menu` or `Shift+F10` menu, `Enter` confirm, `Ctrl+Tab` next tab.
