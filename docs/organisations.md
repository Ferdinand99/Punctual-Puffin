# Organisations

An organisation in Punctual Puffin is a group of people who share projects, clients, tags and a few settings. A new
installation has one organisation, and it works as it always has: everyone you add is in it. You only need this page
when one installation should hold more than one organisation, for example when somebody has to keep their own
projects and clients apart from the others'.

## What belongs to an organisation

- **Per organisation:** the name, the public holiday calendar, the longest timer, whether administrators see
  everyone's time (all under **Settings → Organisation**), and the projects, clients and tags.
- **Per person, wherever they are:** weekly target, vacation days, zones, webhook keys and the Garmin settings.
  They follow the person.
- **For the whole installation:** the time zone (**Settings → General**), the site name, the users, the roles and
  the sign-in settings.

People in one organisation never see the projects, clients, tags or time of another. A link or an id from another
organisation answers "not found", as if it did not exist.

## Who is an administrator

- The **instance administrator** is a person with the role *admin* (**Settings → Users**). They can work in every
  organisation (see [Switching organisation](#switching-organisation)).
- An **administrator of an organisation** is the person who was moved into an organisation of their own (they become
  its administrator in the move, see [Move to own organisation](#move-to-own-organisation)). They see and change the
  people, the settings and the import of their own organisation, and nothing of the others. There is no page yet for
  making someone else an administrator of an organisation.
- Everyone else does not get **Organisation** or **Import**: the page script hides the two tabs and the **Manage**
  heading in the side menu, and the pages themselves answer 403 (forbidden) whether or not the script has run.

New users are put in the first organisation. Moving someone to an organisation of their own is a separate step, see
[Move to own organisation](#move-to-own-organisation).

## Switching organisation

An instance administrator in an installation with at least two organisations gets a picker at the top of the side
menu: choose an organisation and press the button. The same switch is on **Settings → Organisation**, so it also works
without JavaScript. A button sends the choice on purpose: a list that switched as soon as you moved over an option
would move a keyboard user around without asking.

While you work in another organisation:

- A notice at the top of every page says whose organisation it is and has a button back to your own. The server
  puts it in the page, so it is there without JavaScript too. The people, projects, clients, tags and time on the
  pages, and the number beside **Needs a look**, then belong to that organisation, not to yours.
- You are an administrator there: you see its people and projects and can correct their time.
- What you change in someone else's time is marked, and they are asked to approve it, exactly as in your own
  organisation.
- Your own things stay yours: your zones, webhook keys, **Me**, **Security** and the Garmin settings.

The choice lasts until you choose again or sign out. After you sign out, the next sign-in starts in your own
organisation. If a session simply expires, the choice is still there when the same person signs in again. Nobody
but an instance administrator can switch, and a changed or old choice is ignored.

## Move to own organisation

This is how a person who shares an organisation gets one of their own. It is done by the instance administrator, in
the app, and nothing is done automatically on upgrade.

1. Open **Settings → Organisation**, then the person, then **Move to own organisation**.
2. Read the preview. It lists what happens and changes nothing:
   - what only this person uses (their projects, and the clients and tags that belong to them alone) **moves** with
     them;
   - what they share with others is **copied**, so the others keep theirs and the person gets their own copy;
   - the rest **stays**, and is only counted.
   - Their entries, absences, zones and export log follow them. No time changes: start, end, description, breaks,
     status and the review marks are the same afterwards.
3. Give the new organisation a name (it starts as the person's name). The person becomes its administrator, and it
   starts with the settings of the organisation they leave.
4. Type your own password and confirm.

What to know before you press the button:

- **A copy of the whole database is written first**, to `backups/` in the data folder. If the copy cannot be written,
  nothing moves. The move itself is one step that is checked before it is kept: if the data would not be in order
  afterwards, everything is undone and the page lists what was found. There is no undo button afterwards: to go back,
  stop Puffin and put the copy back (see [Installing](install.md#upgrading)). Copy it out of the folder if it should
  live longer than 30 days.
- **A running timer blocks it.** The page says so and nothing changes. Stop the timer, or wait until the person has
  left a zone that has a running entry, and try again.
- If the plan changed between drawing the page and confirming (somebody started a timer, for example), you get the new
  plan to read and confirm again.
- A person who is alone in their organisation has nothing to move, and the page says "No change".
- Webhooks from Home Assistant and Garmin keep working with the same keys. Their events land in the new organisation,
  on the person's own copy of the project.
- A solidtime export is imported per organisation. Importing the same file again does not create duplicates, and the
  moved person's time cannot be imported into the old organisation.
- If the person is an instance administrator, they now belong to the new organisation and switch to see the others.

See also [Privacy and your data](privacy.md) for how long the copies are kept.
