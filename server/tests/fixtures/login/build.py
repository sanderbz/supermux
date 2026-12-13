#!/usr/bin/env python3
"""Regenerate the /login capture fixtures + `cases.jsonl`.

Provenance: the verbatim strings come from the state catalogue built for this
repo (`master-catalog.json`, states `auth.login.*` / `auth.design_login`, CC
2.1.227 pinned) — each line below is a `verbatim` entry of one of those states,
laid out the way a VT grid holds it. The URL is a REAL-SHAPED authorize URL for
the host the catalogue pins (`claude.com/cai/oauth/authorize`, redirect_uri
`platform.claude.com`) with the secrets replaced by same-length gibberish: no
capture of a live PKCE challenge belongs in a repo.

Run:  python3 server/tests/fixtures/login/build.py
"""
import json
import os

HERE = os.path.dirname(os.path.abspath(__file__))

URL = (
    "https://claude.com/cai/oauth/authorize?code=true"
    "&client_id=9d1c250a-e61b-44d9-88ed-5944d1962f5e"
    "&response_type=code"
    "&redirect_uri=https%3A%2F%2Fplatform.claude.com%2Foauth%2Fcode%2Fcallback"
    "&scope=org%3Acreate_api_key+user%3Aprofile+user%3Ainference"
    "&code_challenge=PZKq0mF1WSQ0oYtqO3xVvT4WhK3nGmqLzUvNq2sWQ1k"
    "&code_challenge_method=S256"
    "&state=hVQ0m2rXqvY7bK1cLp9sTfR8dNzE4uJa"
)

PASTE = "Paste code here if prompted > "


def grid(lines, width):
    """Lay `lines` out on a `width`-column VT grid, hard-wrapping like a pty.

    A wrapped row is FULL (exactly `width` chars) and its continuation starts at
    column 0 — which is the only thing that tells a reassembler where a logical
    line broke, because the pty keeps no soft-wrap marker.
    """
    out = []
    for line in lines:
        if line == "":
            out.append("")
            continue
        while len(line) > width:
            out.append(line[:width])
            line = line[width:]
        out.append(line)
    return out


def banner():
    return [
        "▐▛███▜▌ Claude Code v2.1.227",
        "▝▜█████▛▘ Sonnet 4.5 · Claude Max",
        "  ▘▘ ▝▝  ~/projects/supermux",
        "",
    ]


def url_block():
    return [
        "Opening browser to sign in…",
        "",
        "Browser didn't open? Use the url below to sign in  (c to copy)",
        "",
        URL,
        "",
    ]


CASES = []


def case(name, lines, width, **expect):
    text = "\n".join(grid(lines, width)) + "\n"
    # The paste prompt has NO trailing newline — that is a documented trap and
    # the liveness rule depends on it, so the fixture must not add one.
    if text.rstrip("\n").endswith(PASTE.rstrip()) or expect.get("no_final_newline"):
        text = text.rstrip("\n")
    expect.pop("no_final_newline", None)
    fname = f"{name}.txt"
    with open(os.path.join(HERE, fname), "w") as fh:
        fh.write(text)
    row = {"name": name, "file": fname, "width": width}
    row.update(expect)
    CASES.append(row)


# ── 1. the method selector ───────────────────────────────────────────────────
case(
    "method-select",
    banner()
    + [
        "Select login method:",
        "",
        "Claude Code can be used with your Claude subscription or billed based on API usage through your Console account.",
        "",
        " ❯ 1. Claude account with subscription · Pro, Max, Team, or Enterprise",
        "   2. Anthropic Console account · API usage billing",
        "   3. 3rd-party platform · Amazon Bedrock, Microsoft Foundry, or Vertex AI",
        "",
        "Enter to confirm · Esc to cancel",
    ],
    80,
    stage="method_select",
    flow="account",
    options=[
        "Claude account with subscription · Pro, Max, Team, or Enterprise",
        "Anthropic Console account · API usage billing",
        "3rd-party platform · Amazon Bedrock, Microsoft Foundry, or Vertex AI",
    ],
    waiting=True,
)

# ── 2-5. the paste prompt, at four wrap widths ───────────────────────────────
for width in (52, 80, 100, 400):
    case(
        f"paste-prompt-w{width}",
        banner() + url_block() + [PASTE],
        width,
        stage="paste_prompt",
        flow="account",
        url=URL,
        waiting=True,
    )

# ── 6. the field already carries masked keystrokes ───────────────────────────
case(
    "paste-prompt-masked",
    banner() + url_block() + [PASTE + "*" * 24],
    80,
    stage="paste_prompt",
    flow="account",
    url=URL,
    waiting=True,
)

# ── 7. rejection, re-prompted in place ───────────────────────────────────────
case(
    "invalid-code",
    banner()
    + url_block()
    + [
        "Invalid code. Please make sure the full code was copied",
        "",
        PASTE,
    ],
    80,
    stage="invalid",
    flow="account",
    url=URL,
    message="Invalid code. Please make sure the full code was copied",
    waiting=True,
)

# ── 8. success — still needs the Enter that writes the onboarding flags ──────
case(
    "success",
    banner()
    + [
        "Opening browser to sign in…",
        "",
        "Logged in as sander@example.com",
        "",
        "Login successful. Press Enter to continue…",
    ],
    80,
    stage="success",
    flow="account",
    email="sander@example.com",
    waiting=True,
)

# ── 9. /design-login — the IDENTICAL paste prompt, a different flow ──────────
case(
    "design-login",
    banner()
    + [
        "Starting design login…",
        "",
        "Waiting for browser authorization…",
        "",
        "Browser didn't open? Use the url below to sign in  (c to copy)",
        "",
        URL.replace("user%3Ainference", "user%3Adesign%3Aread"),
        "",
        PASTE,
    ],
    80,
    stage="paste_prompt",
    flow="design",
    url=URL.replace("user%3Ainference", "user%3Adesign%3Aread"),
    waiting=True,
)

# ── 10. the error state machine ──────────────────────────────────────────────
case(
    "oauth-error",
    banner()
    + [
        "Opening browser to sign in…",
        "",
        "OAuth error: Failed to exchange authorization code for access token. Please try again.",
        "",
        "Press Enter to retry.",
    ],
    80,
    stage="error",
    flow="account",
    message="OAuth error: Failed to exchange authorization code for access token. Please try again.",
    waiting=True,
)

case(
    "login-interrupted",
    banner() + ["Opening browser to sign in…", "", "Login interrupted"],
    80,
    stage="error",
    flow="account",
    message="Login interrupted",
    waiting=True,
)

# ── 11-13. the three ways a naive matcher goes wrong ─────────────────────────
case(
    "negative-idle-composer",
    banner()
    + [
        "> summarise the diff",
        "",
        "⏺ Done — three files, all in the renderer.",
        "",
        "❯ ",
    ],
    80,
    stage=None,
    waiting=False,
)

case(
    "negative-login-in-scrollback",
    banner()
    + url_block()
    + [
        PASTE + "*" * 60,
        "",
        "Login successful. Press Enter to continue…",
        "",
        "❯ what were we doing?",
        "",
        "⏺ You had just signed back in. Picking up where we left off:",
        "",
        "  1. the renderer wiring",
        "  2. the roster tiers",
        "",
        "❯ ",
    ],
    80,
    stage=None,
    waiting=False,
)

case(
    "negative-prose-quotes-the-prompt",
    banner()
    + [
        "❯ how does the claude login flow work?",
        "",
        "⏺ Claude Code prints an authorize URL and then waits on a masked field",
        "  labelled `Paste code here if prompted > ` for the `code#state` string",
        "  from the callback page. It is pty-only — the transcript records the",
        "  slash command and nothing else.",
        "",
        "❯ ",
    ],
    80,
    stage=None,
    waiting=False,
)

# ── 14. THE COLOUR-TRUE CHANNEL ──────────────────────────────────────────────
# `?ansi=1` is what the chat surface polls, and the native VT re-emits SGR PER
# ROW — every line ends in `\x1b[0m`. A lens that matched on raw rows read the
# paste prompt as `… > \x1b[0m`, failed its end-of-row anchor, and drew nothing
# against a live session while its plain-channel twin reported a login. Found
# live in `login-flow.spec.ts`; pinned here so it stays fixed on both planes.
_wrapped = grid(banner() + url_block() + [PASTE], 80)
_ansi = "\n".join(f"\x1b[0m{l}\x1b[0m" if l else "" for l in _wrapped)
with open(os.path.join(HERE, "paste-prompt-ansi.txt"), "w") as fh:
    fh.write(_ansi)
CASES.append(
    {
        "name": "paste-prompt-ansi",
        "file": "paste-prompt-ansi.txt",
        "width": 80,
        "stage": "paste_prompt",
        "flow": "account",
        "url": URL,
        "waiting": True,
    }
)

# ── 15-18. CLAUDE CODE 2.1.233, VERBATIM OFF A LIVE PTY ──────────────────────
#
# Provenance: `tmux new-session -x 100 -y 40 claude` (2.1.233) in this repo,
# `/login` typed into the running session, `capture-pane -p` after each step,
# 2026-08-17. The URL's PKCE/state values are replaced with same-length
# gibberish; every other byte is the grid as it was.
#
# WHAT THESE PIN, and what shipped without them: the in-session dialog draws the
# composer's echo of the slash command ABOVE it, and BELOW the waiting element it
# draws blank rows plus `Esc to cancel`. Every fixture above ends ON the paste
# prompt, so a lens that anchored the field to the last content row passed the
# whole corpus and then read `Esc to cancel` on the real screen: no card, and the
# supervision freeze released while an OAuth code was live (`login.rs` observe →
# CLEAN_TICKS_TO_RELEASE). The 2.1.233 field also does NOT mask — it echoes what
# was typed — which is why `field-typed` is here beside it.
CC233_RULE = "─" * 100


def cc233(body):
    """The in-session dialog, with the chrome 2.1.233 actually draws around it."""
    return [
        " ▐▛███▜▌   Claude Code v2.1.233",
        "▝▜█████▛▘  Opus 5 (1M context) with high effort · Claude Max",
        "  ▘▘ ▝▝    /opt/projects/supermux",
        "",
        "",
        "❯ /login",
        "",
        CC233_RULE,
        "  Login",
        "",
    ] + body


case(
    "cc233-paste-prompt",
    cc233(
        [
            "  Browser didn't open? Use the url below to sign in (c to copy)",
            "",
            URL,
            "",
            "",
            "  " + PASTE.rstrip(),
            "",
            "  Esc to cancel",
        ]
    ),
    100,
    stage="paste_prompt",
    flow="account",
    url=URL,
    waiting=True,
)

case(
    "cc233-field-typed",
    cc233(
        [
            "  Browser didn't open? Use the url below to sign in (c to copy)",
            "",
            URL,
            "",
            "",
            "  " + PASTE.rstrip() + " ac_9kQ2#hVQ0m2rXqvY7bK1cLp9sTfR8dNzE4uJa",
            "",
            "  Esc to cancel",
        ]
    ),
    100,
    stage="paste_prompt",
    flow="account",
    url=URL,
    waiting=True,
)

case(
    "cc233-method-select",
    cc233(
        [
            "  Claude Code can be used with your Claude subscription or billed based on API usage through your",
            "  Console account.",
            "",
            "  Select login method:",
            "",
            "  ❯ 1. Claude account with subscription · Pro, Max, Team, or Enterprise",
            "    2. Anthropic Console account · API usage billing",
            "    3. 3rd-party platform · Amazon Bedrock, Microsoft Foundry, or Vertex AI",
            "",
            "  Esc to cancel",
        ]
    ),
    100,
    stage="method_select",
    flow="account",
    options=[
        "Claude account with subscription · Pro, Max, Team, or Enterprise",
        "Anthropic Console account · API usage billing",
        "3rd-party platform · Amazon Bedrock, Microsoft Foundry, or Vertex AI",
    ],
    waiting=True,
)

# The rejection, re-prompted in place — with the footer under it. `Press Enter to
# retry.` is deliberately NOT in the chrome list: an error screen must never
# degrade into "still waiting for a code".
case(
    "cc233-invalid",
    cc233(
        [
            "  Invalid code. Please make sure the full code was copied",
            "",
            "  " + PASTE.rstrip(),
            "",
            "  Esc to cancel",
        ]
    ),
    100,
    stage="invalid",
    flow="account",
    message="Invalid code. Please make sure the full code was copied",
    waiting=True,
)

case(
    "cc233-oauth-error",
    cc233(
        [
            "  OAuth error: Request failed with status code 400",
            "",
            "",
            "  Press Enter to retry.",
            "",
            "  Esc to cancel",
        ]
    ),
    100,
    stage="error",
    flow="account",
    message="OAuth error: Request failed with status code 400",
    waiting=True,
)

# ── 2.1.346: the short claude.ai link and the two-row field ─────────────────
# Captured live on a 56-column pane (2026-12-13). The authorize link is back on
# `claude.ai` and short; the label and the field's `>` are drawn on SEPARATE
# rows; the footer is lower-case (`esc to cancel`); and the box rule under the
# dialog carries the session's long title, so only one `─` of it is left. The
# opaque part of the link is same-length gibberish.
URL346 = "https://claude.ai/oauth/authorize?q-T4kZmW8xbRnCvHyJ2pLs7DaEfGuQ5oNiVtXcB3wYrK"
CC346_WIDTH = 56


def cc346(body):
    """The in-session dialog as 2.1.346 draws it in a narrow pane."""
    title = " Fix the release notes for the docs/changelog page… ─"
    return [
        " ▐▛███▜▌   Claude Code v2.1.346",
        "▝▜█████▛▘  Opus 5 · Claude Max",
        "  ▘▘ ▝▝    /opt/projects/acme",
        "",
        "❯ /login",
        "",
        "─" * CC346_WIDTH,
        "  Login",
        "",
        "  Browser didn't open? Use the URL below to sign in (c",
        "  to copy)",
        "",
        URL346,
        "",
    ] + body + ["", "  esc to cancel", title.rjust(CC346_WIDTH)]


case(
    "cc346-paste-prompt",
    cc346(["  " + PASTE.rstrip(" >"), "  >"]),
    CC346_WIDTH,
    stage="paste_prompt",
    flow="account",
    url=URL346,
    waiting=True,
)

case(
    "cc346-field-typed",
    cc346(["  " + PASTE.rstrip(" >"), "  >Zq81xKcVb2LmTr0p#Wn5sYt"]),
    CC346_WIDTH,
    stage="paste_prompt",
    flow="account",
    url=URL346,
    waiting=True,
)

# Prose that ends in a bare `>` under a quoted label is not a field: the label
# must be the row directly above it.
case(
    "cc346-negative-label-not-above",
    cc346(["  " + PASTE.rstrip(" >"), "  the field above is where the code goes", "  >"]),
    CC346_WIDTH,
    stage=None,
    waiting=False,
)

# ── 19-21. the other providers ───────────────────────────────────────────────
# Detected and EXPLAINED, not driven: codex's and kimi's device lifecycles are
# their own, and a half-automation that gets the timing wrong is worse than a
# card that says what is happening and hands over.
case(
    "codex-device-code",
    [
        "Welcome to Codex [v0.147.0]",
        "OpenAI's command-line coding agent",
        "",
        "Follow these steps to sign in with ChatGPT using device code authorization:",
        "",
        "1. Open this link in your browser and sign in to your account",
        "   https://chatgpt.com/deviceauth?user_code=FKDL-XMQP",
        "",
        "2. Enter this one-time code",
        "   FKDL-XMQP",
        "   (expires in 15 minutes)",
        "",
        "Continue only if you started this login in Codex. If a website or another person gave you this code, cancel.",
    ],
    100,
    stage=None,
    waiting=True,
    provider_auth={
        "kind": "device_code",
        "url": "https://chatgpt.com/deviceauth?user_code=FKDL-XMQP",
        "code": "FKDL-XMQP",
    },
)

case(
    "codex-apikey-paste",
    [
        "Welcome to Codex [v0.147.0]",
        "",
        "Paste or type your API key below. It will be stored locally in auth.json.",
        "",
        "API key",
        "  ",
    ],
    100,
    stage=None,
    waiting=True,
    provider_auth={"kind": "api_key"},
)

case(
    "codex-method-picker",
    [
        "Welcome to Codex [v0.147.0]",
        "",
        "Sign in with ChatGPT to use Codex as part of your paid plan",
        "or connect an API key for usage-based billing",
        "",
        " ❯ 1. Sign in with ChatGPT",
        "   2. Sign in with Device Code",
        "   3. Provide your own API key",
    ],
    100,
    stage=None,
    waiting=True,
    provider_auth={"kind": "method_picker"},
)

with open(os.path.join(HERE, "cases.jsonl"), "w") as fh:
    fh.write(
        json.dumps(
            {
                "_": "The shared /login classification corpus. Rust half: "
                "server/tests/login_parity.rs. TypeScript half: "
                "web/tests/unit/login-lens-parity.test.ts. Regenerate with "
                "server/tests/fixtures/login/build.py — never by hand."
            }
        )
        + "\n"
    )
    for row in CASES:
        fh.write(json.dumps(row, ensure_ascii=False) + "\n")

print(f"{len(CASES)} cases")
