# Deployment decision for the offline MCP Events worker

This document records the deployment decision for DEN-35. The offline worker and its public
webhook receiver are not implemented. Local poll subscriptions use no public listener.

## One operator, one HTTPS origin, separate projects

The operator deploys one service with one HTTPS origin. A reverse proxy owns the public TLS
endpoint. It forwards only the webhook path to the service on a private listener. The
operator configures the public origin. A model, project, or event payload cannot set it.
Do not share this listener with the interactive OAuth callback or the MCP tools broker.

Use a project as the authorization boundary. The operator adds each project to an explicit
allowlist that maps its service ID to a canonical workspace and isolated execution identity.
Run project executors under separate OS identities or isolation with equivalent access controls.
Each executor can open only its own workspace, credentials, and queue. A separate `CUPEL_HOME`
without OS isolation does not enforce this boundary.

Keep webhook verification secrets and lease state in an operator-owned intake store, separate
from executors. The ingress resolves an opaque callback route to one project and subscription
before it reads the body. It verifies the signature over the raw body and timestamps before
parsing. Queue records carry the stable project ID and binding, not a path chosen by the sender.
Persist a delivery before acknowledging it. Set per-project and service-wide limits for body
size, intake rate, queue depth, and simultaneous turns.

## Run only approved work

Use the same subscription policy to authorize local and offline turns. The executor checks
project trust, the live account binding, the subscription generation, and its standing
instructions before starting a turn. A revoked subscription or disabled project cannot start
new work. Keep both project-level and service-level stop controls.

The default executor has no tool write grants. Do not satisfy a pending interactive approval
on behalf of a user. An operator who explicitly enables unattended writes must route them
through a separate policy-enforcing broker. The broker still validates the exact arguments.

Recovery must preserve the project boundary and must not replay a dispatched write. Log the
project service ID, execution ID, and outcome, not payloads, arguments, or credentials. Verify
recovery with two project identities and a disposable service with no TUI before enabling
public ingress.
