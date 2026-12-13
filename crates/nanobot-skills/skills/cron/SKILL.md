---
name: cron
description: Schedule reminders and recurring tasks.
---

# Cron

Use the `cron` tool to schedule a reminder or a recurring task. The reply is
delivered back to the chat that asked for it, so a job created in Telegram
answers in Telegram.

## Choosing a schedule

- `every_seconds` — a fixed interval. Use it for "every hour", "every ten
  minutes".
- `cron_expr` — a wall-clock expression: minute, hour, day-of-month, month,
  day-of-week. `0 9 * * *` is nine in the morning, every day. `30 8 * * 1-5`
  is half past eight on weekdays.
- `at` — one time, as an ISO datetime: `2026-02-12T10:30:00`.

A `cron_expr` may carry a `tz`, an IANA timezone such as `Europe/Amsterdam`.
Without one it is evaluated in the instance's timezone.

Give exactly one of the three. Two at once is refused, because there is no
sensible way to combine them.

## Naming

Give the job a short name that says what it is — `weather-monitor`,
`daily-standup`. Without one, the first thirty characters of the message are
used, which is usually worse.

## Listing and removing

- `action: "list"` — every job, with its id.
- `action: "remove"` with `job_id` — cancel a job.

## When not to use it

Do not schedule a periodic background check that should stay quiet when there
is nothing to report. That is what a heartbeat is for: a check that runs on a
schedule and only says something when it has something to say. A cron job that
reports "nothing changed" every hour is noise, and noise trains the user to
ignore the channel.

## Rules

- The message is what the *agent* will do when the job fires. Write it as an
  instruction, not as a notification: "summarise today's unread mail", not
  "your mail summary is ready".
- A job that runs every minute for a year writes a lot of run history. The
  history is bounded, but the turns are not free.
- If the user says "remind me every day at nine", schedule it and confirm the
  time and the timezone in the reply.
