# Eyes coverage

Bookworm publishes `bookworm-operations`, a seven-day dashboard for request
volume, routes, latency, errors, and weekly reading-email outcomes. Reporting
to Eyes needs `EYES_ORG_ID` and `EYES_APP_ID`, which attic doesn't set. The
image build passes its exact Git SHA into the Rust build. A boot-stable process
identity accompanies the manifest and telemetry.

Coverage is passive. The manifest declares no external HTTP monitors and allows
zero `bookworm` instances. Heartbeats come from the running process; stopping or
sleeping does not create an availability incident. Bookworm's web service is
exposed through Tailscale; recurring probes are unnecessary. Quiet weekdays
are normal. Eyes can check the declared cron schedule while a process is known
to be alive. Silence alone does not prove the app is asleep or broken.

cja's `Supervisor` runs all enabled workers. A cron/server error, panic or
unexpected exit cancels its peers and fails the process. SIGTERM/SIGINT stop
accepting HTTP requests and scheduling new cron ticks, then allow current
requests and the active cron tick to finish. The drain is bounded to 30 seconds;
remaining tasks are then aborted and awaited, which logs a warning but still
counts as a clean signal-initiated exit. Process-shutdown reporting
gets up to five seconds afterwards; the combined Eyes/PostHog telemetry flush
gets up to three seconds. The 30 + 5 + 3 = 38-second path leaves 22 seconds
of the 60-second stop grace period the README asks for.
An abrupt platform termination can still interrupt work.
In setec mode (see the README) the `Supervisor` also runs `secret-refresh`,
which keeps the tailnet node alive. If that task ends before
shutdown, the process ends with an error, so that Docker restarts it.

Manifest registration is bounded to ten seconds and precedes heartbeats. A
registration failure logs a warning and lets the app run without heartbeats.
Disabling both server and cron exits without declaring a live process.

The cron-enabled process also emits one complete `cja_manifest` capture to
PostHog at boot for Blink. It declares `bookworm`, the Sunday weekly reading
email cron in `America/New_York`, and no jobs, HTTP monitors, or HogQL checks.
The cron-disabled server does not emit a partial PostHog snapshot. Without
`POSTHOG_PROJECT_TOKEN`, there is no PostHog request; Eyes registration and
heartbeat behavior remain active.

`CRON_DISABLED=true` omits the weekly cron from both the manifest and runtime.
When enabled, the worker and manifest share `America/New_York`; Eyes receives
`CRON_TZ=America/New_York 0 0 18 * * Sun *` for Sunday at 6 p.m. Eastern. This
requires Eyes' timezone-aware schedule parser. The email runs directly in the
cron worker, not as a registered background job.

Each real email attempt creates a `bookworm.weekly_email` trace. Events are:

| event_type | Meaning |
| --- | --- |
| `bookworm.email_started` | An email attempt began. |
| `bookworm.email_skipped` | No reads this week; no SMTP configuration or call needed. |
| `bookworm.smtp_accepted` | SMTP accepted one recipient's message; includes recipient index/count. |
| `bookworm.email_completed` | All recipients' messages were accepted. |
| `bookworm.email_failed` | The attempt failed; the error chain belongs to the same trace. |

SMTP acceptance does not establish inbox delivery. Sends remain sequential
and stop on the first failure. A partial attempt can have acceptance events
and then a failure without completion. The cron worker can retry failed
attempts, so acceptance counts are sends, not unique delivered emails. Empty
recipient lists are configuration errors instead of false successful sends.
New telemetry fields exclude addresses and message contents.

Build the TypeScript assets before Rust (`pnpm install --frozen-lockfile`,
`pnpm run build`); Rust embeds files from `ts/dist`. Database tests use local
PostgreSQL. Email tests use a stub transport and never connect to SMTP.


On attic the container runs `/app/bookworm` directly. The app can't start
without its tailnet login, because it reads its secrets through it.

The rest of this section applies only to `start.sh`, which is kept for going
back to Fly.

It starts Bookworm independently of Tailscale login and HTTPS setup.
An expired node key or rejected `TS_AUTHKEY` leaves the private web UI
unavailable, while the email cron and Eyes initialization can proceed. Tailnet
setup retries every 30 seconds; each login waits at most 30 seconds. It issues
no HTTP probes to the app. Replace `TS_AUTHKEY` in Fly and let the secret update
restart the machine when reauthentication is needed. The application remains
the entrypoint process, preserving signal delivery and its exit status.

`python3 -B -m unittest discover -s tests -p startup_test.py` exercises rejected
and blocked login, eventual login/HTTPS recovery, SIGTERM and app exit status
using local stand-ins. It does not contact Fly, Tailscale, HTTP or SMTP.
