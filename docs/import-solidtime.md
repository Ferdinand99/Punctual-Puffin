# Import from solidtime

Puffin can take over your time from [solidtime](https://www.solidtime.io/): clients, projects, tasks, tags and time
entries. The import can be repeated: the same export imported twice changes nothing, and a newer export adds what is
new and updates what changed in solidtime. So you can keep using solidtime for a while and import again before you
switch.

Only administrators can import: the instance administrator and the administrator of an organisation. The import goes
to the organisation the request works in. An organisation administrator can link people to themselves only, unless
the organisation lets administrators see everyone's time (Settings → Organisation); the instance administrator can
always link anyone.

## 1. Make the people first

The import never creates people. Add everyone whose time you want to bring over under **Settings → Users** first.
If a person's user name in Puffin is the e-mail address they have in solidtime, Puffin links them by itself;
otherwise you choose the person in step 3.

## 2. Export from solidtime

In solidtime, open **Organization → Export**. You get a ZIP file with `meta.json` and CSV files (`members.csv`,
`clients.csv`, `projects.csv`, `tasks.csv`, `tags.csv`, `time_entries.csv` and a few more). The format was checked
against solidtime 0.22 and 0.24; an export whose `meta.json` names another format version is read all the same, with
a warning.

The export is one organisation. To bring over several, import each export on its own.

## 3. Upload and link the members

In Puffin, open **Settings → Import**, choose the ZIP file (at most 50 MB) and **Read the export**. Nothing is
imported yet.

The next page, **Who is who**, lists solidtime's members with their number of entries and their first and last
day. Link each member to a person in Puffin, or **Skip** them. Then choose **Check what the import will do**.

## 4. Check, then import

**What the import will do** shows the counts the import will give: entries to add, update and skip, and the
clients, projects, tasks and tags to add or link. Nothing is saved yet. If it looks right, choose **Import**. If you
change a person after the summary was made, Puffin shows a new summary first and imports nothing.

The upload waits for 30 minutes and is imported only once; after that, upload the file again. When the import is
done, you get a report, and **Settings → Import** keeps a list of earlier imports with their reports.

## What is imported, and how

- **Clients, projects, tasks and tags** are linked to the ones in Puffin with the same name, or added. Projects are
  matched on their name and their client: the same name under another client is another project. Imported projects
  count toward the weekly target, like new projects; switch that off per project afterwards if needed. A project's
  colour becomes the nearest Puffin colour.
- **Time entries** keep their description, start and end, project, task, tags, and whether they are billable with
  their rate. They are marked as imported. solidtime and Puffin both store times in UTC; the pages show them in the
  instance's time zone (Settings → General).
- **What you did in Puffin wins.** An imported entry that someone changed in Puffin since (any change, an approval
  or added breaks included) is left as it is. One that was deleted in Puffin is never brought back. Clients,
  projects, tasks and tags that already exist are never renamed or changed, and one that was imported and later
  deleted in Puffin is not added again.
- **Possible duplicates.** An imported entry that overlaps one of the person's own entries in Puffin is added and
  marked "Possible duplicate", so the days around the switch-over are easy to check under **Needs a look**.
- **Imported entries are not "changed by someone else".** The administrator who imports is recorded as the one who
  added them, but they are not marked for the person to approve.

## What is skipped

Skipped entries are counted in the report, each kind on its own line:

- entries that were still running in the export;
- breaks in solidtime (solidtime stores worked time as separate entries, so no worked time is lost);
- entries of members you did not link to a person;
- entries whose end is not after their start, or that are longer than 24 hours;
- entries that end after today;
- entries imported earlier for another person (when a member is later linked to someone else);
- entries imported earlier and changed or deleted in Puffin since;
- clients, projects, tasks or tags without a usable name.

## Limits

An export of a household or a small team is far below them:

- the upload: at most 50 MB, and at most 50 MB unpacked (per file and in all);
- at most 100 000 rows per CSV file, and at most 64 columns per row;
- at most 64 tags on one time entry.

An export over a limit is refused with a message that names the file (and the line), and nothing is imported.

Large imports are written in short steps, so timers, zones and webhooks keep working while an import runs.

## If an import fails

After a failed import, upload the same file again: it completes the import without making anything twice. Entries
the failed run had written already are recognised by their solidtime id and left as they are.

The import keeps a link between each solidtime member and the Puffin person (deleted with the person's data, see
[Privacy](privacy.md)), and a record of each run with the file's SHA-256 checksum.
