"""
The synthetic corpus's pull requests.

Each case is one merged pull request in the repository build.py makes: a title
and description as an author would write them after the change, and the files it
adds or edits. `before` is a file's content on main (None for a new file);
`after` is its content once the PR merges. No two cases touch the same path, so
each PR's diff is the same whatever order they merge in.

The plan, and which rules govern each PR, are not here. They come from
tests/fixtures/scope_corpus/golden.json, which the Rust tests already hold the
rule index to, so the labels have one source. A case with no entry there is a
change no rule governs, and carries its own `plan`.

The code is small and only needs to look like what the PR says it does: the
diff-as-query arms read it, and the title and body are what the plan-hook arms
read.
"""

CASES = [
    {
        "name": "refresh-token-rotation",
        "title": "Rotate refresh tokens on every use",
        "body": (
            "A redeemed refresh token is now revoked and replaced by a new one, "
            "so a stolen token stops working after its first use. Revocation is "
            "checked before the signature."
        ),
        "files": [
            ("services/auth/oauth/refresh.ts", None, """\
import { issueAccessToken, issueRefreshToken } from "./tokens";
import { isRevoked, revoke } from "./revocation";

export async function redeemRefreshToken(token: string) {
  if (await isRevoked(token)) throw new Error("refresh token already used");
  const claims = await verifyRefreshToken(token);
  await revoke(token);
  return {
    accessToken: await issueAccessToken(claims.sub),
    refreshToken: await issueRefreshToken(claims.sub),
  };
}
"""),
            ("services/auth/oauth/tokens.ts", """\
export async function issueRefreshToken(subject: string) {
  return sign({ sub: subject, typ: "refresh" }, { expiresIn: "30d" });
}
""", """\
export async function issueRefreshToken(subject: string) {
  return sign({ sub: subject, typ: "refresh", jti: crypto.randomUUID() }, { expiresIn: "30d" });
}
"""),
        ],
    },
    {
        "name": "jwks-key-rollover",
        "title": "Publish the next signing key before it signs",
        "body": (
            "The JWKS document now lists the incoming public key one rotation "
            "ahead of the key that signs, so verifiers have it cached by the "
            "time tokens carry its kid."
        ),
        "files": [
            ("services/auth/jwks/keys.ts", """\
export const signingKeys = [{ kid: "2026-10", use: "sig", alg: "RS256" }];
""", """\
export const signingKeys = [
  { kid: "2026-10", use: "sig", alg: "RS256" },
  { kid: "2026-12", use: "sig", alg: "RS256", activateAfter: "2027-01-01" },
];
"""),
            ("services/auth/jwks/document.ts", """\
import { signingKeys } from "./keys";

export const jwksDocument = () => ({ keys: signingKeys });
""", """\
import { signingKeys } from "./keys";

export const jwksDocument = () => ({
  keys: signingKeys.map(({ activateAfter, ...publicKey }) => publicKey),
});
"""),
        ],
    },
    {
        "name": "new-temporal-activity",
        "title": "Add the invoice reconcile activity",
        "body": (
            "Adds a reconcile activity to the existing worker. It takes a typed "
            "input and is registered on the invoices workflow."
        ),
        "files": [
            ("backend/workers/activities/reconcile.py", None, """\
from dataclasses import dataclass

from temporalio import activity


@dataclass
class ReconcileInput:
    invoice_id: str
    ledger: str


@activity.defn
async def reconcile_invoice(params: ReconcileInput) -> bool:
    return await match_ledger(params.invoice_id, params.ledger)
"""),
            ("backend/workers/workflows/invoices.py", """\
class InvoiceWorkflow:
    async def run(self, invoice_id: str):
        await workflow.execute_activity(post_invoice, invoice_id)
""", """\
class InvoiceWorkflow:
    async def run(self, invoice_id: str):
        await workflow.execute_activity(post_invoice, invoice_id)
        await workflow.execute_activity(reconcile_invoice, ReconcileInput(invoice_id, "main"))
"""),
        ],
    },
    {
        "name": "workflow-branch-change",
        "title": "Send the welcome email before provisioning",
        "body": (
            "Reorders the onboarding workflow so the welcome email goes out "
            "first. Provisioning keeps its retry policy, and replays of "
            "in-flight runs follow the old order."
        ),
        "files": [
            ("backend/workers/workflows/onboarding.py", """\
class OnboardingWorkflow:
    async def run(self, account: AccountInput):
        await workflow.execute_activity(provision_account, account)
        await workflow.execute_activity(send_welcome_email, account)
""", """\
class OnboardingWorkflow:
    async def run(self, account: AccountInput):
        if workflow.patched("welcome-first"):
            await workflow.execute_activity(send_welcome_email, account)
            await workflow.execute_activity(provision_account, account)
        else:
            await workflow.execute_activity(provision_account, account)
            await workflow.execute_activity(send_welcome_email, account)
"""),
        ],
    },
    {
        "name": "pin-cloud-provider",
        "title": "Upgrade the AWS provider to 5.44",
        "body": (
            "Bumps the pinned AWS provider from 5.31 to 5.44 and refreshes the "
            "lock file so every engineer plans against the same version."
        ),
        "files": [
            ("infra/terraform/versions.tf", """\
terraform {
  required_providers {
    aws = { source = "hashicorp/aws", version = "= 5.31.0" }
  }
}
""", """\
terraform {
  required_providers {
    aws = { source = "hashicorp/aws", version = "= 5.44.0" }
  }
}
"""),
            ("infra/terraform/.terraform.lock.hcl", """\
provider "registry.terraform.io/hashicorp/aws" {
  version     = "5.31.0"
  constraints = "5.31.0"
}
""", """\
provider "registry.terraform.io/hashicorp/aws" {
  version     = "5.44.0"
  constraints = "5.44.0"
}
"""),
        ],
    },
    {
        "name": "lambda-timeout-increase",
        "title": "Give the report generator more time",
        "body": (
            "The report generator was cut off waiting on a slow export call. "
            "Raises its timeout to 120s and its memory to 1024MB, with the "
            "reason beside each number."
        ),
        "files": [
            ("infra/terraform/lambda/reports.tf", """\
resource "aws_lambda_function" "reports" {
  function_name = "reports"
  timeout       = 30
  memory_size   = 512
}
""", """\
resource "aws_lambda_function" "reports" {
  function_name = "reports"
  # The export call downstream takes up to 90s at p99.
  timeout = 120
  # Sized for the largest tenant's report held in memory.
  memory_size = 1024
}
"""),
            ("infra/terraform/modules/lambda/main.tf", """\
variable "timeout" {
  default = 30
}
""", """\
variable "timeout" {
  default     = 30
  description = "Seconds; callers with slow downstream calls set their own."
}
"""),
        ],
    },
    {
        "name": "login-form-server-action",
        "title": "Submit the login form through a server action",
        "body": (
            "The credential form posts to a server action that sets the session "
            "cookie, so the browser never holds the token."
        ),
        "files": [
            ("web/lib/auth.ts", """\
export async function createSession(userId: string) {
  return { userId };
}
""", """\
import { cookies } from "next/headers";

export async function createSession(userId: string) {
  const token = await signSession(userId);
  cookies().set("session", token, { httpOnly: true, secure: true, sameSite: "lax" });
}
"""),
            ("web/app/login/actions.ts", None, """\
"use server";
import { createSession } from "@/lib/auth";

export async function login(formData: FormData) {
  const user = await verifyCredentials(formData.get("email"), formData.get("password"));
  await createSession(user.id);
}
"""),
            ("web/app/login/page.tsx", """\
export default function LoginPage() {
  return <LoginForm onSubmit={postCredentialsFromBrowser} />;
}
""", """\
import { login } from "./actions";

export default function LoginPage() {
  return <LoginForm action={login} />;
}
"""),
        ],
    },
    {
        "name": "component-story-keyboard",
        "title": "Stories for the combobox's keyboard behavior",
        "body": (
            "Stories for keyboard traversal, the empty result state and the "
            "failed lookup, each with an accessibility assertion."
        ),
        "files": [
            ("web/components/Combobox/Combobox.stories.tsx", None, """\
import { expect, userEvent, within } from "@storybook/test";

export const KeyboardTraversal = {
  play: async ({ canvasElement }) => {
    const box = within(canvasElement).getByRole("combobox");
    await userEvent.type(box, "{arrowdown}{arrowdown}{enter}");
    await expect(box).toHaveAccessibleName("Assignee");
  },
};

export const EmptyResults = {
  play: async ({ canvasElement }) => {
    await expect(within(canvasElement).getByRole("status")).toHaveTextContent("No matches");
  },
};
"""),
            ("web/.storybook/preview.ts", """\
export const parameters = { layout: "centered" };
""", """\
export const parameters = { layout: "centered", a11y: { test: "error" } };
"""),
        ],
    },
    {
        "name": "latency-histogram",
        "title": "Record request duration as a histogram",
        "body": (
            "Request duration is an OpenTelemetry histogram with buckets chosen "
            "for our latency targets. Attributes stay low-cardinality: route "
            "template and status class only."
        ),
        "files": [
            ("packages/telemetry/src/latency.ts", None, """\
import { metrics } from "@opentelemetry/api";

const meter = metrics.getMeter("gateway");

export const requestDuration = meter.createHistogram("http.server.duration", {
  unit: "ms",
  advice: { explicitBucketBoundaries: [5, 10, 25, 50, 100, 250, 500, 1000, 2500] },
});

export function recordRequest(route: string, status: number, ms: number) {
  requestDuration.record(ms, { route, status_class: `${Math.floor(status / 100)}xx` });
}
"""),
        ],
    },
    {
        "name": "gateway-graceful-shutdown",
        "title": "Shut the service registry down cleanly",
        "body": (
            "Cancels routing work in flight, waits for it, and makes a second "
            "shutdown call a no-op."
        ),
        "files": [
            ("services/gateway/routing/registry.py", """\
class ServiceRegistry:
    def stop(self):
        self._services.clear()
""", """\
import asyncio


class ServiceRegistry:
    async def stop(self):
        if self._stopped:
            return
        self._stopped = True
        for task in self._inflight:
            task.cancel()
        await asyncio.gather(*self._inflight, return_exceptions=True)
        self._services.clear()
"""),
        ],
    },
    {
        "name": "redact-log-fields",
        "title": "Redact personal data in the shared logger",
        "body": (
            "Field redaction moves into the logger, so no call site has to "
            "remember to strip emails and tokens before logging."
        ),
        "files": [
            ("packages/logger/src/redact.ts", None, """\
const REDACTED_FIELDS = new Set(["email", "token", "authorization", "phone"]);

export function redact(fields: Record<string, unknown>) {
  return Object.fromEntries(
    Object.entries(fields).map(([key, value]) => [key, REDACTED_FIELDS.has(key) ? "[redacted]" : value]),
  );
}
"""),
            ("packages/logger/src/index.ts", """\
export function log(event: string, fields: Record<string, unknown> = {}) {
  sink.write(JSON.stringify({ event, ...fields }));
}
""", """\
import { redact } from "./redact";

export function log(event: string, fields: Record<string, unknown> = {}) {
  sink.write(JSON.stringify({ event, ...redact(fields) }));
}
"""),
        ],
    },
    {
        "name": "tighten-row-policies",
        "title": "Tighten the invoices row policies",
        "body": (
            "Per-tenant row level security on invoices now applies to every "
            "role but the migrator, and the reporting query names the policy "
            "it relies on."
        ),
        "files": [
            ("backend/db/policies/invoices.py", """\
INVOICES_POLICY = "CREATE POLICY tenant_read ON invoices FOR SELECT USING (true)"
""", """\
INVOICES_POLICY = (
    "CREATE POLICY tenant_read ON invoices FOR SELECT "
    "USING (tenant_id = current_setting('app.tenant_id')::uuid)"
)
"""),
            ("backend/db/reports/queries.py", """\
MONTHLY_TOTALS = "SELECT tenant_id, sum(total) FROM invoices GROUP BY tenant_id"
""", """\
# Relies on the tenant_read policy on invoices; run it as the app role.
MONTHLY_TOTALS = "SELECT sum(total) FROM invoices"
"""),
        ],
    },
    {
        "name": "retire-graphql-field",
        "title": "Deprecate Order.customerName",
        "body": (
            "Marks the legacy customerName field deprecated and points callers "
            "at its replacement. Nothing is removed; the resolver keeps "
            "answering."
        ),
        "files": [
            ("services/api/graphql/schema.graphql", """\
type Order {
  id: ID!
  customerName: String
}
""", """\
type Order {
  id: ID!
  customerName: String @deprecated(reason: "Use customer { displayName }")
  customer: Customer
}
"""),
            ("services/api/graphql/resolvers/order.ts", """\
export const Order = {
  customerName: (order) => order.customer_name,
};
""", """\
export const Order = {
  customerName: (order) => order.customer_name,
  customer: (order) => ({ displayName: order.customer_name }),
};
"""),
        ],
    },
    {
        "name": "ci-credential-handling",
        "title": "Read the deploy credential from the secret store",
        "body": (
            "The deploy workflow read its credential from a file in the "
            "repository. It now comes from the encrypted secret store and is "
            "injected as an environment variable at run time."
        ),
        "files": [
            (".github/workflows/deploy.yml", """\
jobs:
  deploy:
    steps:
      - run: scripts/ci/deploy.sh --credential-file deploy/credential.json
""", """\
jobs:
  deploy:
    steps:
      - run: scripts/ci/deploy.sh
        env:
          DEPLOY_CREDENTIAL: ${{ secrets.DEPLOY_CREDENTIAL }}
"""),
            ("scripts/ci/deploy.sh", """\
#!/usr/bin/env bash
credential="$(cat "$2")"
deploy --credential "$credential"
""", """\
#!/usr/bin/env bash
: "${DEPLOY_CREDENTIAL:?DEPLOY_CREDENTIAL must be set}"
deploy --credential "$DEPLOY_CREDENTIAL"
"""),
        ],
    },
    {
        "name": "trace-the-router",
        "title": "Trace every dispatch through the router",
        "body": (
            "Every dispatch now produces a span with bounded attributes, and "
            "dispatches are counted by outcome."
        ),
        "files": [
            ("services/gateway/routing/dispatch.py", """\
async def dispatch(request):
    handler = registry.lookup(request.route)
    return await handler(request)
""", """\
async def dispatch(request):
    with tracer.start_as_current_span("gateway.dispatch") as span:
        span.set_attribute("route", request.route_template)
        handler = registry.lookup(request.route)
        try:
            response = await handler(request)
        except Exception:
            dispatch_count.add(1, {"outcome": "error"})
            raise
        dispatch_count.add(1, {"outcome": "ok"})
        return response
"""),
            ("services/gateway/telemetry/spans.py", None, """\
from opentelemetry import metrics, trace

tracer = trace.get_tracer("gateway")
dispatch_count = metrics.get_meter("gateway").create_counter("gateway.dispatch.count")
"""),
        ],
    },
    {
        "name": "activity-failure-logging",
        "title": "Log one record per failed activity, with the cause chain",
        "body": (
            "When a Temporal activity raises, it emits a single structured log "
            "record carrying the whole cause chain, instead of one line per "
            "exception."
        ),
        "files": [
            ("backend/workers/activities/failures.py", None, """\
def cause_chain(error: BaseException) -> list[str]:
    chain = []
    while error is not None:
        chain.append(f"{type(error).__name__}: {error}")
        error = error.__cause__
    return chain


def log_activity_failure(activity_name: str, error: BaseException) -> None:
    logger.error("activity_failed", activity=activity_name, causes=cause_chain(error))
"""),
            ("backend/workers/activities/base.py", """\
async def run_activity(fn, params):
    return await fn(params)
""", """\
from .failures import log_activity_failure


async def run_activity(fn, params):
    try:
        return await fn(params)
    except Exception as error:
        log_activity_failure(fn.__name__, error)
        raise
"""),
        ],
    },
    {
        "name": "web-component-edit",
        "title": "Add a size prop to Button",
        "body": "Button takes a size of sm, md or lg and keeps md as the default.",
        "files": [
            ("packages/web/src/components/Button.tsx", """\
export function Button({ label }: { label: string }) {
  return <button className="btn">{label}</button>;
}
""", """\
export function Button({ label, size = "md" }: { label: string; size?: "sm" | "md" | "lg" }) {
  return <button className={`btn btn-${size}`}>{label}</button>;
}
"""),
        ],
    },
    {
        "name": "api-handler-edit",
        "title": "Return the currency on an order",
        "body": "Adds currency to the orders response, validated against the request schema.",
        "files": [
            ("packages/api/src/handlers/orders.ts", """\
export async function getOrder(req: Request) {
  const order = await orders.find(req.params.id);
  return { id: order.id, total: order.total };
}
""", """\
export async function getOrder(req: Request) {
  const { id } = orderParams.parse(req.params);
  const order = await orders.find(id);
  return { id: order.id, total: order.total, currency: order.currency };
}
"""),
        ],
    },
    {
        "name": "web-test-edit",
        "title": "Cover Button's size prop",
        "body": "A test for each size, using the shared button factory.",
        "files": [
            ("packages/web/src/components/Button.test.tsx", """\
test("renders its label", () => {
  render(<Button label="Save" />);
});
""", """\
test("renders its label", () => {
  render(<Button label="Save" />);
});

test.each(["sm", "md", "lg"])("applies the %s size", (size) => {
  const props = buttonFactory.build({ size });
  render(<Button {...props} />);
  expect(screen.getByRole("button")).toHaveClass(`btn-${size}`);
});
"""),
        ],
    },
    # Changes no rule governs: a selector should answer nothing for these.
    {
        "name": "readme-typo",
        "plan": "Fix a typo in the README's install section.",
        "title": "Fix a typo in the README",
        "body": "Corrects 'recieve' to 'receive' in the install section.",
        "files": [
            ("README.md", """\
# Example

Run the installer to recieve the latest build.
""", """\
# Example

Run the installer to receive the latest build.
"""),
        ],
    },
    {
        "name": "contributing-guide",
        "plan": "Document how to run the project's checks in the contributing guide.",
        "title": "Document the local checks",
        "body": "Adds a section on running the formatter and the tests before opening a PR.",
        "files": [
            ("docs/contributing.md", None, """\
# Contributing

Run the formatter and the tests before you open a pull request.
"""),
        ],
    },
]
