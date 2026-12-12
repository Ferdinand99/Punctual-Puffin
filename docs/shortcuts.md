# iPhone Shortcuts

**Not available yet.** A recipe for an iPhone Shortcut that reads workouts from Apple Health and sends them to Puffin
is postponed. There is nothing to set up on the iPhone today.

What you can use instead:

- **Garmin through Home Assistant.** If your workouts are in Garmin Connect and you run Home Assistant, Puffin makes
  a recipe that sends them automatically. See [Workouts from Garmin](home-assistant.md#workouts-from-garmin).
- **Log a workout.** The button on the Today page books a workout by hand: the type, the day, the start, the length
  and an optional name, on your project for workouts.

The workout webhook already takes workouts from other senders (`"source": "health"` or `"other"`, with `end`
instead of `duration_s` if that is easier). Its contract is in
[The webhooks](home-assistant.md#post-apihooksworkout-workouts), so a Shortcut or another program you build
yourself can use it now.
