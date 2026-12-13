# Privacy and your data

Puffin stores what a time sheet needs, on your own server, and nothing is ever sent anywhere automatically. Exports
are files you download. Every person can see what Puffin stores about them and delete it in the app: **Settings → Me
→ Privacy and your data**.

This page says the same as that page in the app.

## What Puffin stores

| What | Kept |
|---|---|
| Time entries: project, description, start and end, breaks, tags, where each came from (by hand, timer, zone, workout or import), whether it needs a look and why, who made it and last changed it, and whether another entry took over from it. | Until it is deleted |
| Absence: the day, holiday or sickness, the hours and a note. | Until it is deleted |
| Zones: the name you give each zone, its project and its rules (delay, grace, longest stay). Never a place, an address or coordinates. | Until it is deleted |
| Zone events from Home Assistant: which zone, in or out, when it happened, when it arrived and its event id; and notes about stays that made no entry or whose hours were deleted. | 90 days |
| Workouts: the id from the source, the start, the length, the type and an optional name, and when Puffin first and last saw them. | Until it is deleted |
| Webhook keys: a hash of each key (never the key itself), its first characters, its label, and when it was made, last used and revoked. | Until it is deleted |
| Your settings: weekly targets over time, vacation days per year, pinned projects and the project for workouts. | Until it is deleted |
| The export log: which period was exported, in which format, by whom and when (not the file). | 730 days |
| The change log: who changed what in your entries, absences, zones, keys and settings, with the values before and after. | Until it is deleted |
| Import links: which member of an imported solidtime export is you. | Until it is deleted |
| Your account: user name, display name, role, password hash, passkeys, the two-factor secret and recovery codes (when two-factor sign-in is on), language, when it was made and last signed in, and whether it is active. | Until the account is deleted on the Users page |
| Copies of the whole database that Puffin takes before an upgrade, and before an administrator moves a person to an organisation of their own (in the data folder). | 30 days; the 2 newest copies from before an upgrade are always kept, those from a move are not |
| Server log lines: sign-ins and failed sign-ins (user name and address), and deletions of data (ids and counts, not contents). Puffin writes them to the server's output and keeps none itself. | As long as the server keeps its logs |

Puffin never stores coordinates, GPS tracks, routes, maps, heart rate or other training data. Home Assistant sends
only the zone, in or out, the time and an event id; a workout sends only the five fields above. Anything else in a
request is ignored.

Changes you made to other people's time or to shared projects stay in their history.

## Who sees what

- Each person sees their own time.
- Whether administrators see and can change everyone's time is a setting (Settings → Organisation). A change an
  administrator makes to someone's time is marked, and that person approves it or undoes it.
- Zones and webhook keys belong to one person. A key only works for its own person's zones and workouts.

## The nightly clean-up

Once a night, at 03:00 in the instance's time zone (Settings → General) (or as soon as Puffin runs after that time), Puffin removes:

- zone events, and the notes about stays, older than 90 days;
- export log rows older than 730 days;
- copies of the database taken before an upgrade or a move to an own organisation that are older than 30 days, apart from the 2 newest copies from before an upgrade.

Zone events are kept for 90 days so that late events and corrections still give the right entries (Puffin reads the
events of the last 9 days) and so that you can see what came in when something looks wrong.

## Deleting a person's data

- **Your own data:** Settings → Me → **Privacy and your data**, then **Delete the data**.
- **Someone else's data** (an administrator): Settings → Organisation → the person → **Delete data**.

Puffin lists what will be deleted with the number of rows of each kind. To confirm, type the person's user name and
your own current password. Then everything in the list above that belongs to the person is removed at once: entries
with their breaks and tags, absences, zones with their events and notes, webhook keys, workouts, settings, the export
log and the change log rows about the person. There is no soft delete and no undo.

- The account stays, so signing in still works. Deleting the account itself is done on the Users page, and that
  removes the rest of the person's data with it.
- The change log keeps one row that says the data was deleted, by whom and how much, but not what it was.
- After a deletion Puffin rewrites the database file, so the deleted rows leave no readable copy in it.
- Copies of the database taken before an upgrade or a move to an own organisation can still hold the data until they
  are removed: after 30 days, apart from the 2 newest copies from before an upgrade, which are always kept. Backups made by whoever runs the server are outside Puffin.

Signed in with a passkey and forgot your password? An administrator can reset it, or delete the data for you.
