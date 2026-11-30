# Harness Meet Companion (unpacked)

A Manifest V3 Chrome/Edge companion for capturing **displayed live captions** from a meeting you are already attending in your own browser. It does not join meetings, automate a bot, use the discontinued Meet Media API, or collect Google credentials/cookies. Google Meet's DOM is not a supported API, so explicit caption-area selection is required; compatibility with a particular Meet layout is not guaranteed.

## Install locally

No store publication or external installation is part of this project.

1. Use a trusted HTTPS Harness server. `http://localhost` and `http://127.0.0.1` are also allowed for local development; other HTTP origins are rejected.
2. Chrome: open `chrome://extensions`, enable **Developer mode**, choose **Load unpacked**, and select this `extensions/meet-companion` directory.
3. Edge: open `edge://extensions`, enable **Developer mode**, choose **Load unpacked**, and select the same directory.
4. Sign in to Harness and to Google Meet yourself, in the normal browser pages. The extension never asks for either password.

The only base permissions are `activeTab`, `scripting`, and `storage`. Meet is not a declared host permission and the content script is injected only after explicit Start. The popup requests optional access to **one chosen Harness origin** when you save pairing. The broad HTTPS pattern in `optional_host_permissions` is a declaration of what may be requested, not granted access to all sites.

## Pair, start, select, stop

1. In Harness, open **Meetings**, create/open your meeting, and choose **Start / pair**. This explicitly enables ingestion and replaces any previous grant.
2. Immediately copy the pairing JSON shown once. It contains the Harness origin, meeting ID, capture token, and expiry. Paste it only into the extension popup, never into the Meet DOM. You can instead enter the server, meeting ID, and token in the separate popup fields.
3. Choose **Save pairing & request access** and approve only the displayed Harness origin. Plaintext pairing is kept in `chrome.storage.session`, restricted to trusted extension contexts. The content script cannot read it. The server stores only a SHA-256 token hash.
4. Open the exact `https://meet.google.com/abc-defg-hij` tab in which you are already a participant. Enable Google Meet's live captions.
5. Click the extension icon and **Start on this Meet tab**. In the fixed page control, hover/click the visible live-caption container. Use **Parent** or **Back** to adjust it, then **Confirm captions**. Body/html, hidden, and page-wide/oversized elements are rejected. Only the confirmed container is observed.
6. Keep **Harness capturing captions / Stop** visible. Captions are sent as bounded client-ID/revision updates, so edits replace the current segment instead of appending cumulative copies. Replays are idempotent. Speaker names remain unknown unless the selected caption markup explicitly provides both a speaker and caption text; Harness never guesses identity.
7. Choose **Stop** in the meeting or **Stop & revoke** in the popup (or **Stop / revoke** in Harness). Stop deletes the server grant and clears extension session pairing. Restarting always requires a fresh explicit Start/pair in Harness and a fresh token.

If the selected element disappears or the meeting URL changes, capture pauses and queued captions are reported unsent. Start and select again; the extension does not automatically capture a new meeting. **Unpair** clears local credentials and stops the page control, but it does not claim to revoke the server grant when no Stop request was made—use Harness **Stop / revoke** for that.

## Connection troubleshooting

- **Access denied / stopped / expired:** confirm the Harness meeting is live, the token has not expired, and you did not restart pairing elsewhere. Start replaces the previous token. Sign in to Harness again and generate a fresh pairing.
- **Cloudflare Access:** use the browser profile that already passes the same Access application as Harness. The worker sends `credentials: "include"` only to the paired Harness origin so existing Access cookies can accompany its requests; it has no `cookies` permission and never reads cookie values. Cross-origin redirects are rejected rather than followed with pairing credentials.
- **Access works in Harness but not in the worker:** browser third-party-cookie/site-data policy, partition blocking, or an Access policy that excludes extension service-worker requests can prevent the existing cookie from being sent. Allow the Harness site in that browser profile, or use its supported Tailscale/private-network route. Do not weaken Access for everyone to work around one profile.
- **Network loss:** check the server origin, HTTPS certificate, VPN/Tailscale, and optional origin permission under the extension's Site access details. The page control reports retries, unsent captions, and drops; it never silently reports success.
- **No captions:** enable Meet captions first, then reselect the actual visible caption container. Do not select the whole video/page. A Google layout change may require choosing a different parent. This project does not hardcode or claim tested support for minified Google class names.
- **Expired local session:** closing the browser can clear session storage. This is expected; pair again from Harness. No plaintext capture token is persisted on the server or in extension local storage.

## Privacy and actual limits

- Captures only text displayed inside the selected captions container: no audio, whole-page scraping, chat, participant-list capture, Google OAuth token, or cookie reading.
- Pairing tokens are random 256-bit values, scoped to one meeting's ingest/stop paths, valid for at most 8 hours, and unusable as Harness account sessions. Ingest never accepts a Harness session or cookie in place of the capture token. Existing Access cookies are only an additional network gate.
- Transcript/notes rows are owner-isolated with Postgres row-level security. Stop/revoke and ingest lock the meeting and recheck status, enabled owner, grant hash, expiry, and the 8-hour capture window transactionally.
- Limits: 50 segments and 256 KiB per ingest request; 8,000 bytes per caption; 200 bytes per known speaker; 5,000 segments and 2,000,000 text bytes per meeting. The page holds at most 100 queued updates/200,000 estimated queued bytes and at most 100 current caption blocks. Excess/oversized items are visibly dropped or rejected.
- Retry backoff is bounded at 30 seconds. The in-page queue is deliberately volatile: navigation, stop, expiry, or page reload can lose unsent captions, and the control reports them rather than pretending durable delivery.
- Each explicit extension Start creates a fresh capture session and caption reducer. Old upload responses cannot restore captions into a later session or use its pairing. Hidden, accessibility-only, offscreen, and clipped text is excluded from extraction.
- Cumulative extensions or truncations retain a segment when the speaker is unchanged; unrelated text or a changed speaker starts a new segment even when the page reuses a DOM element. Identical repeated words in the same element with no observed gap cannot be distinguished from an unchanged caption. A complete rewrite may be recorded as a new segment.
- Notes generation is manual, works live or stopped, has no tools or learning writes, uses at most 120,000 transcript-input bytes and 1,800 output tokens, and has a 90-second deadline covering model discovery, queueing, and completion. Notes/export preserve the original capture order when older captions are revised. Output records source transcript revision, model, and time. A changed transcript or notes revision produces a separate conflict preview rather than replacing a newer draft.
- Meetings can export Markdown, plain text, or JSON and can be deleted with their transcripts, notes, and grants. The token appears once in Harness; list/open responses do not return token hashes or plaintext.
