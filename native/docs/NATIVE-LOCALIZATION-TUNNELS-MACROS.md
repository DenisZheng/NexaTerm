# Native localization slice: forwarding, macros, display, history

Base cumulative native 5d1654d2ec4508974a8583c500cbac2b3bda85ca. Actual
existing native panel implementations only, plus paired presentation catalog.
No new dependencies, network/protocol/worker changes.

- SSH independent forwarding: profile/rule selection, local/dynamic/remote
  review controls, exact loopback/reverse GatewayPorts warning and no-local-
  auth SOCKS5 warning, ephemeral proxy/SSH credential prompt, start/stop/
  saved rules, actual listener state/relay counts and credential outcomes.
  RemoteCancelUnconfirmed remains a distinct terminal receipt with raw
  escaped error and explicit verify/acknowledge wording; no false stopped
  or remote binding scope claim. Typed TunnelText dynamic review/receipt
  messages and typed ForwardRuleSpec branches retain exact endpoint values.
  External Workspace close guard's existing rule-description entrypoint stays
  Chinese; all local panel callers use actual selected locale. Frozen profile
  labels and other identity-related route suffix strings remain untouched.
- Macro panel: single pane in-memory only, privacy/ordinary shell restrictions,
  explicit CR review, recording versus manually authored step, exact timing,
  start/stop/clear/ack and actual receipt outcomes. ChannelAccepted is never
  described as execution confirmed; old or uncertain write acknowledges and
  stops without retry. Raw command/escaped text and owner identities unchanged.
- Global terminal display: same draft/persist-next-launch behavior, cursor/
  color scheme/geometry summaries, readable/stale/dirty warnings, no repaint
  or runtime setting change/remote input added here. Active panes unchanged.
- Command library history child: typed notice keys for read/review/delete/
  clear failure, actual reveal/clear/delete labels and high-risk plaintext
  review, exact entry count/recipient admission count and raw escaped command.
  No copy, replay, or command path added; exact history CAS preserved.

Source-only fmt/diff checks. Existing Chinese tests preserved plus English
assertions in exact unknown-forward-ack and late-macro-receipt tests. Parent
warm strict desktop/complete workspace tests pending. No real GUI, secrets,
host or command executed. Stored prior notices may retain original language
until next event; owner identity strings, raw worker errors and other panels
remain separate. No Workspace/SshView/editor/guard shared changes.
