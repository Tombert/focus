# Focus

An offline-first, OmniFocus-style task manager as a mobile PWA. Rust/WASM core with
SQLite, Wombat theme, and sync to a WebDAV server using OmniFocus's `.ofocus` format.

## Build & run

```sh
nix build            # → ./result is the deployable static site
nix run              # serves ./result on http://localhost:8080 (PORT=… to change)
nix develop          # shell with cargo, wasm-bindgen, wasm-opt, clang for wasm32
cargo test -p of-core                      # core tests (native, fast)
bash scripts/build-web.sh dist             # incremental build inside `nix develop`
```

Deploy `result/` to any static host **over HTTPS**: OPFS storage and service workers
need a secure context (`localhost` also counts). On iPhone, open the site in Safari, then
**Share → Add to Home Screen**.

## Deployment (k3s + Cloudflare tunnel)

Copy `deploy/deploy.env.example` to `deploy/.deploy.env` (gitignored) and fill in the
server's ssh target, the public hostname and the Cloudflare tunnel name. Then
`deploy/deploy.sh` runs `nix build` and bakes the site into an Apache image
(`deploy/Dockerfile`, `deploy/httpd.conf`). The image serves the PWA at `/` and WebDAV at
`/dav/` on the same origin, so no CORS is needed. The script builds the image on the arm64
k3s server, imports it into containerd, applies `deploy/k8s/focus.yaml` (namespace `focus`,
Traefik ingress by Host), and adds the hostname to the server's existing Cloudflare tunnel
(`/etc/cloudflared/config.yml`, backed up before each edit) with a DNS route.
WebDAV data lives in `/var/lib/focus-dav` on the server. The WebDAV login is generated on
the first deploy into `deploy/.dav-credentials` (gitignored) and stored in the cluster only
as a bcrypt htpasswd Secret.

In the app: Settings → server `https://<your hostname>/dav/`, plus that user and password.

## Phone apps (Capacitor)

`native/` wraps the same build in native iPhone and Android apps with
[Capacitor](https://capacitorjs.com). They bundle the web app, so they start offline, and add
what a phone web app can't do well:

- **Notifications**: the next 60 reminders (due, planned, available, custom alerts) are
  scheduled with the system, so they arrive when Focus is closed and offline. Any change, sync
  or opening the app refreshes them; tapping one opens the item. On Android they ring at their
  exact times (the app declares `USE_EXACT_ALARM`); if a system denies that, they fall back to
  approximate times rather than sending you to settings.
- **Haptics**: the system haptic engine.
- **Android back button**: closes a sheet, then goes back, then leaves the app.

Each keeps its own local database and syncs through WebDAV like any other device. They run at
the origins `capacitor://localhost` (iPhone) and `https://localhost` (Android), so the WebDAV
server must allow those by CORS, with the preflight `OPTIONS` allowed without a login.
`deploy/httpd.conf` does this; for other servers see the CORS example above.

### Builds and releases

`.github/workflows/ios.yml` (the name is historical: GitHub numbers runs per workflow file, and
the run number is the version) builds the web app with Nix on Linux, then the iPhone app on
GitHub's macOS runner and the Android app on Linux. On `main` it publishes one GitHub Release,
"Focus 1.0.N", with `Focus.apk` and `Focus.ipa` (the five newest are kept), and updates a
SideStore/AltStore source.

### Android

Download `Focus.apk` from the latest release on the phone and open it (allow your browser to
install apps when asked). To get updates automatically, add this repository's URL in
[Obtainium](https://github.com/ImranR98/Obtainium). No expiry, no computer.

CI signs the APK with a key from two repository secrets: `ANDROID_KEYSTORE_B64` (the `.jks`,
base64) and `ANDROID_KEYSTORE_PASSWORD`. Make one once and keep it (Android only installs an
update signed with the key the app was installed with):

```sh
keytool -genkeypair -keystore release.jks -storetype PKCS12 -alias focus -keyalg RSA \
  -keysize 4096 -validity 36500 -dname "CN=Focus"
base64 -w0 release.jks | gh secret set ANDROID_KEYSTORE_B64
gh secret set ANDROID_KEYSTORE_PASSWORD
```

Without the secrets CI makes a debug APK (an artifact of the run, not released).

### iPhone without a Mac

Without Apple credentials CI produces an unsigned `Focus.ipa`. Two ways onto an iPhone:

**SideStore (free Apple ID, no Mac).** SideStore is an AltStore fork that re-signs apps on the
phone, so after setup no computer is needed.

1. Turn on Developer Mode on the iPhone (Settings → Privacy & Security).
2. On a computer, install SideStore with [iloader](https://github.com/nab138/iloader) (Linux,
   macOS, Windows; on Linux `usbmuxd` must be running to reach the phone over USB). You sign in
   with your Apple ID in iloader, and it also places SideStore's pairing file.
3. In SideStore → Sources → +, add
   `https://github.com/Tombert/focus/releases/download/sidestore-source/source.json`, then
   install Focus from it. New builds show up as updates.
4. SideStore refreshes the signature on the phone (a free Apple ID's apps expire after 7 days;
   an expired app keeps its data and opens again after a refresh). A free account allows three
   sideloaded apps at a time, SideStore included.

Local notifications work with a free Apple ID; nothing in Focus needs push entitlements.

**TestFlight (paid Apple Developer Program).** To have CI sign the app and upload it:

1. Join the Apple Developer Program.
2. In the developer portal, register the bundle ID `io.github.tombert.focus` (or change
   `appId` in `native/capacitor.config.json` and `PRODUCT_BUNDLE_IDENTIFIER` in the Xcode
   project to your own) under Certificates, Identifiers & Profiles → Identifiers.
3. In App Store Connect, create the app (Apps → + → New App) with that bundle ID.
4. In App Store Connect → Users and Access → Integrations, create an API key with the
   **Admin** role (needed for cloud signing). Download the `.p8`.
5. Add repository secrets: `APPLE_TEAM_ID` (Membership details), `ASC_KEY_ID`,
   `ASC_ISSUER_ID`, and `ASC_KEY_P8` (the whole `.p8` file).
6. Run the workflow (Actions → Phone apps → Run workflow, or push). It signs with
   Apple-managed certificates and uploads the build; it appears in TestFlight after Apple's
   processing (often 10–30 minutes). Add yourself as an internal tester and install it with
   the TestFlight app. Each build may ask an export-compliance question in App Store Connect.

Local work on the native project (Node 24):

```sh
nix build && cd native && rm -rf www && cp -rL ../result www && chmod -R u+w www
nix shell nixpkgs#nodejs_24 -c sh -c 'npm ci && npx cap sync'
```

## Architecture

```
main thread (web/app.js, ~no deps)  ──postMessage──▶  Web Worker (web/worker.js)
  DOM only: rows, sheets, gestures                    └─ of-worker.wasm (crates/worker)
                                                          ├─ of-core (crates/core)
                                                          │   SQLite (OPFS, sahpool VFS)
                                                          │   derived state · queries · undo
                                                          │   repeats · NL dates · .ofocus sync
                                                          └─ WebDAV over fetch
```

* **No wasm on the UI thread.** First paint never waits on the 2.4 MB SQLite module, and
  the last-viewed screens paint from a cache before the worker is up.
* **Derived state is stored.** Availability, sequential blocking, inherited defer/due/flag
  and tree order are recomputed per affected project after each write, so every
  perspective is a cheap indexed query.
* **Undo/redo and sync dirty-tracking are SQLite triggers**, generated from column lists,
  so every mutation path gets both.
* **Custom perspectives compile to parameterized SQL** (`query.rs`): nested all/any/none
  rules over availability, tags (including nested tags), projects/folders, every date field,
  estimate, text (FTS5), notes, repeat, and item type, with grouping and sorting.

Measured in headless Chromium on a 2,000-task database (worker round trip included):
worker ready ~70–100 ms · inbox 0.2 ms · home counts 1–2 ms · project tree 1–2 ms ·
forecast 3 ms · FTS search 2 ms · open project to painted DOM ~21 ms · writes 7–10 ms
(mostly OPFS flush) · fresh-device sync of ~4k entities ~330 ms.

## WebDAV sync

Settings → server URL, username, password, folder (default `OmniFocus.ofocus`). Sync
runs on launch, 4 s after edits, every 5 min while visible, and when the device comes back online.

Browsers only allow the requests if the server allows this origin. Either **serve the app
from the same origin as WebDAV** (simplest), or enable CORS. The preflight `OPTIONS`
request must succeed **without** authentication. nginx example:

```nginx
location /dav/ {
    if ($request_method = OPTIONS) {
        add_header Access-Control-Allow-Origin  "https://focus.example.com";
        add_header Access-Control-Allow-Methods "GET, PUT, DELETE, PROPFIND, MKCOL, OPTIONS";
        add_header Access-Control-Allow-Headers "Authorization, Depth, Content-Type";
        add_header Access-Control-Max-Age 86400;
        return 204;
    }
    add_header Access-Control-Allow-Origin "https://focus.example.com" always;
    auth_basic "dav"; auth_basic_user_file /etc/nginx/dav.htpasswd;
    dav_methods PUT DELETE MKCOL; dav_ext_methods PROPFIND;
    create_full_put_path on;
    alias /srv/dav/;
}
```

### Calendars

Settings → Calendars → **Import .ics file** (on iPhone the picker opens Files; installed
desktop PWAs can also open `.ics` files directly). Events show in Forecast, with a dot
per event in the date strip. Tap one for details or to turn it into an action. If the file
has to-dos (VTODO), Focus offers to add them as Inbox actions, with due/start dates,
priority → flag, categories → tags, and repeat rules. Re-importing a file with the same
calendar name replaces it.

`ics.rs` handles RRULE (including BYSETPOS), RDATE, EXDATE, moved and cancelled instances,
all-day and multi-day events, VTIMEZONE definitions, and zone names without definitions
(resolved through the browser's `Intl` data). Occurrences are expanded at import for a
window from 30 days back to 400 days ahead, so Forecast reads are indexed range queries.
The window slides forward on launch.

Calendars sync through WebDAV in a `Focus Calendars/` folder next to the `.ofocus`
database (`calsync.rs`). The folder holds one `<uid>.ics` per calendar plus a
`calendars.json` manifest with each calendar's name, color, visibility, content hash,
modification time, and deletion tombstones. Each calendar merges independently: the newer
change wins, and a newer delete beats an older edit. A device downloads a file only when its
hash changes, then expands it locally. With an encrypted database, these files are
encrypted with the same key. The folder sits outside `.ofocus`, so OmniFocus never sees it. Subscribing to calendar URLs isn't supported: most calendar hosts
don't send CORS headers, so the browser can't fetch them directly.

### Desktop

In a window at least 1000px wide you get:
- a sidebar with the main views, perspectives and all active projects;
- the inspector as a panel on the right rather than a pop-up;
- hover states and a right-click menu on rows;
- Ctrl/⌘-click to select several rows;
- keyboard control.

Drag rows to reorder them:
- drop on the top or bottom edge of a row to place it before or after;
- drop on the middle to make it a subtask;
- drop onto a sidebar project or Inbox to move it there.

Shift-click selects a range; dragging a selection moves all of it.

Shortcuts (press `?` for the full list):

| Key | Action |
| --- | --- |
| `j` / `k` or arrows | Move between rows (the inspector follows along) |
| `Enter` | Open the row |
| `Space` | Complete |
| `f` | Flag |
| `n` | New action |
| `Tab` / `⇧Tab` | Indent / outdent |
| `←` / `→` | Collapse / expand |
| `⌫` | Delete |
| `⌘Z` / `⇧⌘Z` | Undo / redo |
| `⌘O` / `⌘K` (Ctrl on Windows/Linux) | Quick Open |
| `⇧F` | Focus on this project, or unfocus |
| `/` | Search |
| `1`–`6` | Switch views |
| `s` | Sync |

### Focus

Focus narrows the whole app to a few projects or folders, as in OmniFocus. While it's on:
- Flagged, Forecast, Review, Tags, Completed, Search, perspectives, the home counts and the
  sidebar only show items from the focused projects;
- focusing a folder includes every project inside it, nested folders too, and projects added
  to it later;
- Inbox items always show, because they don't belong to a project yet;
- a purple bar under the header shows what's focused. Tap it to change the focus, or tap
  **Unfocus**.

Ways to start: the ◎ button on the home screen, **Focus…** in a list's or Projects' ••• menu,
**Focus on this project** in a project's ••• menu, `⇧F` on desktop, or `⇧Enter` in Quick Open.
Focus belongs to the device and doesn't sync, so a phone and a laptop can focus on different things.

### Quick Open

`⌘O` or `⌘K` (Ctrl+O / Ctrl+K on Windows and Linux), the ⇶ button on the home screen, or
**Quick Open** at the bottom of the sidebar. Type a few letters to jump to:
- any project, folder, tag or perspective;
- any built-in view.

Matching is fuzzy: `jt` finds *Japan Trip*. Use ↑/↓ and Enter to open; `⇧Enter` focuses on the
project or folder instead. Picking a folder opens Projects with that folder expanded. Quick Open
always searches every project, even ones hidden by Focus.

### Subtasks

Any action can have subtasks, nested as deep as you like (OmniFocus calls a task with
subtasks an action group). There are three ways to make them:
- **Inspector:** the Subtasks section lists them and has **+ Add subtask**.
- **Indent / Outdent:** long-press to select rows, then **More**. Indent makes them subtasks
  of the item above; Outdent moves them back out.
- **Move to:** search for any action and move the selection under it.

**Reordering on a phone or tablet:** hold a row until it lifts, then drag without letting go.
As with the mouse, drop on the top or bottom edge of a row to place it before or after, or on
the middle to make it a subtask. The list scrolls when you drag near the top or bottom edge.
While selecting (long-press, or ••• → Select), each row has a ≡ grip; dragging a grip moves
all selected rows together. Reordering works in projects, action groups and the Inbox.

Tap the count and arrow on the right of a parent row to collapse or expand its subtasks.
The project's ••• menu has Collapse all and Expand all. Collapsed state is saved on each device.

Subtasks sync through the normal OmniFocus format, so they show up in OmniFocus as action groups.

### Itineraries: a calendar file as a project

A trip or event schedule exported as `.ics` can become a project (core `itinerary.rs`): each
event an action, due when it starts, its length as the estimate, location and description
as the note. Import the file in Settings → Calendars and choose **Add as project**, or use a
project's ⋯ → **Update from calendar file…**. Events written in another zone offer to set
the project's time zone, so times read as they do on the itinerary.

When a newer version of the file arrives, importing it again shows what will change and
then updates the project and the calendar together:

- fields still as the file had them are updated; a field you changed is left alone and
  listed;
- new events are added in their place in the schedule; your own actions stay where they are;
- actions whose events are gone are removed, unless you changed or completed them;
- actions you deleted aren't brought back;
- a renamed event is followed by its UID, or, when the tool that made the file gave it a
  new UID, by having the same start and length as the old one.

The first update of a project made another way matches actions to events by name. Each
action remembers its event and what the file last said about it; that syncs through
`Focus Settings/itinerary.json`, so any device can apply the next version. Undo reverts an
import completely.

### Project time zones

A project can have its own time zone (inspector → Time zone), e.g. a trip abroad. Its
dates then show in that zone with the city ("Due Dec 18 8:00 AM Tokyo"), and typed dates
("fri 2pm") are read in that zone. Times are still stored as exact moments, as OmniFocus
stores them, so nothing shifts for other clients. When the device itself changes zone (you
land in Tokyo), the app notices when it comes back to the foreground, or within a minute
while open, and redraws: Today, Forecast and "tomorrow" follow the new zone, and a project
in the zone you're now in stops showing the city after its times. The zone itself isn't part of the
OmniFocus format. It syncs through `Focus Settings/projects.json` beside the database,
encrypted like the database, with the newest change per project winning.

### Perspectives sync

Custom perspectives sync between your Focus devices through
`Focus Settings/perspectives.json`, encrypted like the database. For each perspective the
newest change wins, and a delete beats edits made before it. Perspectives you made before
this feature existed upload on the next sync. OmniFocus's own perspectives use a format
Focus doesn't read, so the two apps don't share them.

### Rich-text notes

Notes keep OmniFocus formatting: bold, italic, underline, strikethrough and links show as
formatted, and plain web addresses can be tapped. Tap a note to edit it in place. A small
toolbar adds B / I / U / S, Link (`⌘K` on desktop) and Clear; `⌘B`, `⌘I` and `⌘U` work too.

The database keeps the plain text (for search) and, only for formatted notes, the original
OmniFocus XML (`rt` column, `richtext.rs`). Formatting Focus can't show (fonts, colours,
paragraph styles, attachments) is kept and written back, so editing a note here doesn't strip
it for OmniFocus. Notes imported by older versions lost their formatting; the first sync
after upgrading reads it back from the server, unless the note has been edited since.

### App icon badge

Settings → App icon badge puts a count on the home-screen icon: overdue, overdue + due soon
(the default), flagged, or off. It counts everything, whatever the device is focused on. On
iPhone, iOS only shows badges for apps allowed to send notifications: tap **Allow badge** and
accept. The count updates whenever Focus is open or syncs. It can't update in the background
without a push server.

### Notifications

Settings → Notifications → **Remind me** shows a system notification when an item comes due,
and optionally when its planned date arrives or it becomes available (defer date passes).
Clicking one opens the item. It's per device and not synced.

They only fire **while Focus is open**: in any window or tab on a computer, even minimized
or in the background, but on iPhone only while it's on screen. Web apps can't schedule
notifications ahead of time; doing that needs a push server, which would make Focus more
than static files plus WebDAV. Every open window checks every 20 seconds for items that came
due since the last check (`reminders` in query.rs), so reminders arrive within about a
minute. A shared timestamp in localStorage, updated under a Web Lock, makes sure several
windows show each reminder once. After Focus was closed or the computer slept, the next
check catches up on the last 3 days; more than three at once become one summary.

**Custom alerts.** The inspector's Alerts row adds extra reminders to an item: relative to
its due date ("1 hour before due", or any offset like `30m`, `2h`, `3d`) or at a fixed time.
They fire through the same notifications, whatever the Due/Planned/Available choices. They
sync through `Focus Settings/alerts.json` (encrypted with the database; newest change per
item wins), aren't part of undo, follow duplicates, and templates keep the relative ones.
OmniFocus's own notification settings aren't read: their storage format isn't documented.

### Links

Every item has a link, `https://<host>/?open=<id>`: ⋯ → **Copy link** in the inspector, the
row menu, or a project's ⋯ menu. Clicking one (say, in another item's note) opens that item;
`omnifocus:///task/<id>` links from OmniFocus open the same item here too.

`/?add&name=…` creates an action, like OmniFocus's `omnifocus:///add`. Optional: `note`,
`due`, `defer`, `planned` (natural language, e.g. `due=fri%205pm`), `flagged=1`,
`tags=A,B` (existing tags), `project=Name`, `estimate=30m`. It asks to confirm first unless
`autosave=1`. On iPhone, links open in Safari rather than the Home Screen app, which has its
own separate storage, so they're most useful on a computer or Android.

### Appearance

Settings → Appearance: Dark (the Wombat palette, default), Light, or Match system. Per
device. On iPhone the status bar style is read at launch, so reopen the app after switching.

### CSV export

**Export CSV** in a project's or list's ⋯ menu and the selection bar's More menu; Settings →
Export → **Export everything as CSV** (remaining items, or everything including completed and
dropped). Columns follow OmniFocus's CSV export (Task ID as an outline number like `2.1.3`,
Type, Name, Status, Project, Folder, Tags, Start/Due/Planned/Completion dates, Duration,
Flagged, Repeat, Notes). Dates are in the project's time zone. On a phone it opens the share
sheet; on a computer it downloads.

### Forecast tag

Pick a tag in Settings → Forecast (or Forecast → ⋯ → Forecast tag) and actions with it, or
any of its subtags, show in Forecast's Today under the tag's name, whatever their dates.
Items already overdue or due today stay in those sections instead of showing twice, and
items deferred past today wait. Today's box in the date strip counts them. The choice syncs
to your other Focus devices through `Focus Settings/prefs.json`.

### TaskPaper

**Copy as TaskPaper** (project ⋯ menu, the row menu, or **More** while selecting) puts the
items and everything inside them on the clipboard as TaskPaper text, the same outline format
OmniFocus copies:

```text
Japan Trip: @parallel(false) @due(2026-12-26 17:00)
	Day 1:
		- Senso-ji @defer(2026-12-18 08:00) @tags(Travel, Home : Phone) @estimate(2h) @flagged
			Nakamise shopping street opens around 9-10.
```

**Paste TaskPaper…** (Inbox, Projects or a project's ⋯ menu) does the reverse. Lines ending in
`:` are projects at the top level of a paste outside a project, and action groups otherwise;
`- ` starts an action; other lines are notes for the item above. Tabs or consistent spaces nest
items. Supported tags: `@defer`/`@start`, `@due`, `@planned`, `@estimate` (`30m`, `1h30m`),
`@flagged`, `@tags(A, Parent : Child)`, `@done`, `@dropped`, `@parallel(false)`,
`@autodone(true)`, `@repeat-rule` and `@repeat-method`. Any other `@word` is a tag. Missing tags
are created. Plain text with no markers at all becomes one action per line. Dates accept
anything the date fields do, and are read in the project's time zone if it has one. A paste is
one undo step.

### Templates

A template is a normal project kept in a folder named **Templates**: project ⋯ →
**Save as template** copies a project there, on hold. Because templates are ordinary OmniFocus
data, they sync everywhere, OmniFocus included. **Projects → ⋯ → New from template…**, or
**Use this template…** from inside one, asks for:

- a value for each `«placeholder»` used in names or notes (`Trip to «City»`);
- a date for the template's anchor: its due date, else its defer date, else its earliest date.
  Every other date moves with it, in wall-clock time, so 5 pm stays 5 pm across daylight-saving
  changes;
- a folder.

The copy is active, with completion cleared. Tags, notes, estimates, repeats, the project time
zone and attachments come along.

### Attachments

Add files to any action or project from the inspector: **+ Add file**, paste a screenshot or
file into it, or drop files onto it on desktop. Images get thumbnails. Tap an attachment to
preview it (images, PDF, video, audio, text), share it to another app, save it, rename it or
remove it. Duplicating an action or using a template copies its attachments. Rows with
attachments show a paperclip. Files can be up to 50 MB.

Attachments sync between Focus devices through a `Focus Attachments/` folder next to the
database (`attach.rs`): `attachments.json` lists each file's action, name, type, size and
SHA-256, plus deletion tombstones, and each file is stored as `Focus Attachments/<id>`. With an
encrypted database both are encrypted with the document key, so the server sees neither names
nor contents. Every device downloads every file during sync, so attachments open offline.
Renames merge newest-first; a delete beats older renames; attachments of a deleted action are
removed. Attachment changes aren't part of undo.

These are separate from attachments made in OmniFocus itself. OmniFocus keeps those inside its
database in a layout that isn't publicly documented: Focus preserves them untouched (and the
attachment markers in notes), but can't show or open them yet.

### Motion

Lists change in place: when items are completed, added, synced in or reordered, rows that
stay slide to their new positions, new ones fade in, and removed ones fade out underneath
(FLIP, `morph` in app.js). A checked item fills, ticks and is struck through, then stays
about a second before leaving, and each further check restarts that pause, like OmniFocus.
Swiping reveals a green check or an orange flag that "arms" with a haptic tick past the
threshold. Screens slide like a navigation stack on phones (View Transitions) and crossfade
on the desktop layout; sheets can be pulled down by their header. Haptics use
`navigator.vibrate` on Android and Safari's switch-control haptic on iPhone (iOS 18+). All of
it turns off under the system's Reduce Motion setting.

### Quick entry

New Action understands one line: `Call Sam fri 2pm #Phone @Life Admin ! ~15m // re: lease`.
`#tag` (existing, longest match, spaces allowed; else a new tag, `#"two words"`),
`@project` (existing active projects), `due`/`by`, `defer`/`start`, `plan` + a date, or a bare
date phrase for the due date ("tomorrow 5pm", "next week", "in 3 days", "on sat", "at noon").
Words that are also names or ordinary words ("Tom", "May", "sun") are only dates after a
keyword. `!` flags, `~30m` is the estimate, ` // ` starts the note. Recognized parts are
highlighted as you type and listed under the field (core `quick.rs`).

### Plan My Day

A timeline of today or tomorrow: calendar events, actions planned at a time (pinned), and
then the day's past-due, due, flagged, forecast-tag, planned and becoming-available actions
fitted into the free time between events within work hours (default 9–18, ⋯ menu), in that
priority order, each taking its estimate or 30 minutes. What doesn't fit is listed below,
with the totals and an "overbooked" warning. Drag a block to plan it at that time (15-minute
steps; touch: hold, then drag); tap to open it. Nothing is stored besides planned dates
(core `plan.rs`).

### Timeline and forecasts

**Timeline** (home, sidebar, or a project's ⋯ → Timeline & forecast) is a Gantt chart of what's
already in your projects, scheduled by core `sim.rs`: you're one person, so actions happen one
at a time, inside work hours and work days (Plan My Day's ⋯ → Work hours) and around timed
calendar events. Sequential projects and groups do one step after another; parallel ones
don't; an action can't start before its defer or planned date; its length is its estimate (30
minutes if none, drawn dashed). Earliest due goes first, then flagged, then outline order.
The overview shows each project as a bar with its 50–95% finish range and on-time odds; a
project shows its actions, groups as summary bars, arrows for sequential steps and links,
and its due date. Drag a bar to plan an action for that day.

Forecasts replay that schedule 1,000 times with random durations: from an action's
**estimate range** when it has one (`~2h-6h` in quick entry, or inspector → Planning; the
estimate is the likely time), else from how timed work compared to its estimates (once 10
actions are timed), else 0.8× to 2× the estimate. Each project gets the dates by which 50%,
85% and 95% of the replays finished, how often every due date was met (also shown as a badge
in Projects and Review), and the actions whose uncertainty moves its finish most.

Inspector → **Planning** also has **Waits on**: link an action to any other item in any
project; it's blocked (like an on-hold tag) until that's done, and scheduled after it, and a
**timer** (a bar at the bottom while running; completing the action stops it). Five or more
timed, completed actions calibrate forecasts to how your estimates really hold up. Ranges,
links and timed minutes aren't part of the OmniFocus format: they sync through
`Focus Settings/planning.json` (encrypted with the database; newest change per item wins),
so OmniFocus keeps just the estimate and doesn't see the links.

### Filtered search

Search understands filters mixed with words: `due this week #Phone not flagged call`. Tags
(`#`), projects and folders (`@`), `flagged` / `!`, `not` or `-#tag` to exclude, availability
(`available`, `completed`, `deferred`, `blocked`, `everything`), dates (`due` / `defer` /
`planned` / `completed` / `added` / `modified` + `today`, `tomorrow`, `this week`, `next week`,
`last week`, `this month`, `within 3 days`, `last 7 days`, `before fri`, `by fri`, `after dec 1`,
a date, or `none`; also `overdue`, `soon`, `no due`), estimates (`<30m`, `over 1h`,
`no estimate`), `inbox`, `projects`, `repeating`, `has note`. What it understood shows as chips;
the rest is searched in names and notes. The filters are the same rules custom perspectives
use (core `filter.rs`), so **Save as perspective** keeps the search, with relative dates
staying relative.

### Review insights

The top of Review summarizes what the data says (core `insights.rs`): actions completed per
week for eight weeks; **stalled** projects (nothing done or changed in three weeks);
projects with **nothing to do next** (all deferred or blocked, or nothing left); actions that
**keep getting pushed back** (defer or due moved later three or more times, from item
history); actions **untouched** for two months; the Inbox's size and age; and, once there's
timed work, how it compares with estimates. Tap any entry to open it.

### History and Recently Deleted

Every change to an action or project, made here or arriving by sync, is kept as a version
on the device (100 per item). Inspector ⋯ → **History…** shows them with what changed and
can restore an earlier version's name, note, dates, flag, estimate and repeat. Settings →
**Recently Deleted** brings back deleted items (with their tags, under their old parent if it
still exists) for 180 days. After upgrading, the first sync reads the server's transactions
once to fill in older versions.

### Archive

Settings → **Archive…** → **Archive old items** moves completed and dropped items older than
a chosen age (whole finished projects and groups; nothing with an open action or an
attachment under it) out of the database, which also removes them from OmniFocus. They're
kept in `Focus Archive/archive.json` next to the database (encrypted with it), so every Focus
device can search and restore them, with their original ids.

### Compaction

Like OmniFocus, Focus replaces the server's transaction files with a single snapshot,
automatically once there are 100, or with Settings → **Compact database**. The snapshot is
named after the newest transaction, so devices that have seen it read nothing. It only runs
when nothing can be lost: this device has synced everything, the history has a single head,
and every OmniFocus device that synced in the last 90 days has seen that head (its `.client`
file). Elements Focus doesn't model are carried over unchanged, and Focus "clients" that synced
only once (a browser tried once) are tidied away. The versions in the old files are added to
item history first.

### Storage format

The `.ofocus` directory has the same layout as OmniFocus's: a
`00000000000000=<random>+<id>.zip` master snapshot, `YYYYMMDDHHMMSS=<parent>+<id>.zip`
delta transactions (the transaction's own id last; Focus before December 2026 wrote
`<id>+<parent>` and a dated base, which is still read and compacted into the new form).
Each is a zip of `contents.xml` in the OmniFocus v2 namespace: `task`, `folder`, `context` = tag, `task-to-tag`), and
per-client `…=<client>.client` plists with tail identifiers. XML elements this app doesn't
model are kept verbatim and written back, so edits here don't strip other clients' fields.
Conflicts: per entity, the newer `modified` wins; a remote delete beats a local edit.

### Encryption

Encrypted databases use OmniFileStore's format (`ofocus/crypt.rs`): the cleartext
`encrypted` plist holds PBKDF2 parameters and an RFC 3394-wrapped key blob; each file is
`OmniFileEncryption` header + 64 KiB AES-128-CTR segments with truncated HMAC-SHA256
MACs + a file MAC. The passphrase is the sync password unless Settings → Encryption
passphrase is set. PBKDF2 (1M rounds) runs through WebCrypto, and the unwrapped key is
cached on the device, so the derivation happens once rather than on every sync. New
databases are encrypted by default (Settings toggle). Output is checked against an
independent decryptor written from Omni's published spec.

**Caveats.** The format is implemented from public knowledge of OmniFocus's files and
checked against OmniFocus-style fixtures, **not yet against a real OmniFocus
database**. Please test with a copy first. Not supported yet: attachments (kept in the XML, files not downloaded), and
OmniFocus's own perspectives and settings (Focus perspectives sync among Focus devices only).

## Features

Done: Inbox (+ Clean Up), Projects (folders, parallel / sequential / single-action lists,
active / on hold / completed / dropped, review intervals), action groups with sequential
and complete-with-last-action, multiple and nested tags (on hold / dropped block tasks),
defer / due / planned dates with natural-language entry ("fri 2pm", "+3d", "next month"),
estimates, notes, flags (inherited), repeats (RRULE incl. BYDAY/BYMONTHDAY; fixed,
defer-again, due-again; completed copy kept as history), Forecast (past-due + 14-day strip),
Flagged, Review, Completed, full-text Search, custom perspectives with live preview,
undo/redo, swipe (→ complete, ← flag), long-press multi-select with batch actions,
move / convert to project / duplicate, group and sort options on project, inbox, flagged and tag lists
(remembered per list; grouping or sorting a project flattens it to its actions), offline + installable.

Also done: Focus mode, Quick Open, rich-text notes, perspective sync, app icon badge,
desktop layout with keyboard shortcuts, drag-to-reorder with mouse or touch, forecast tag,
TaskPaper copy/paste, project templates, file attachments, notifications while open, custom
alerts, item links and add-action URLs, light theme, CSV export, natural-language quick
entry, Plan My Day, item history and Recently Deleted, archive, compaction, Timeline (Gantt)
with Monte Carlo forecasts, estimate ranges, cross-project links, and a timer, filtered
search, Review insights.

Not yet: background notifications (needs a push server; see Notifications), calendar
subscriptions (URL feeds), location tags. Attachments made in OmniFocus are kept but not shown.
