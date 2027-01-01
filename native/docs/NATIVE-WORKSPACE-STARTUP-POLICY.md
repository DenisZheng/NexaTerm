# Explicit workspace startup policy (core A/B)
The core adds a native-only workspace-policy.json next to workspace.json. Its two explicit opt-ins (restore_parked_on_launch and record_layouts) default false and are separate from ui-preferences.json and legacy Tauri settings. Loading never writes, repairs, upgrades or enables them. The bounded strict schema, exact revision/content CAS, first-create no-clobber and directory durability error preserve the old observed state on stale or unconfirmed writes.

ProfileStore::prepare_startup_restore returns Disabled, a typed Manual reason, or an opaque move-only Ready plan. Disabled does not read the snapshot. A current nonempty fully restorable snapshot, no omitted tabs or old directory metadata, at most 20 panes, and the exact fresh catalog are required. No automatic previous fallback, re-resolution by name, partial snapshot, or non-SSH downgrade. PreparedStartup::verify consumes the ticket, verifies current policy, exact current/previous document, full catalog, selected rows and all Targets, returning inert ApprovedWorkspace metadata and the exact baseline/policy for a later desktop-owned parked hydration. The consuming caller remains responsible for exact window identity, lifecycle, visibility and empty workspace; subsequent explicit connection admission still rechecks current configuration, viewport and owner. These independent files are not an atomic cross-file transaction and the method does not guarantee stability against a later external writer.

The snapshot read now uses the existing bounded ordinary-file helper, rechecks old exact content before publication and first writer uses no-clobber; no snapshot schema change. Capture excludes entire unsupported tabs, including actual/configured jump, X11 or vault routes, without direct fallback; existing old direct bindings now classify newly vault-bound rows as Changed. Labels in the manual capture review use the same eligibility as capture.

The desktop now exposes Preferences → Workspace startup. The user explicitly saves the next-launch restore setting through the same exact-CAS policy store; an unconfirmed/stale save disables changes until explicit reload. This changes no currently displayed workspace, and the independent record_layouts field is preserved. Persistent recorder activation remains deferred and is explicitly described as unavailable in this slice; the existing per-window recording action is unchanged.

Only normal Workspace construction calls the startup planner, synchronously before user interaction/first display. The exact initial WindowId, tab/active/next-tab identity and context/close epoch must still describe the original blank workspace. No delayed startup callback can overwrite a newly created tab. On a verified complete current snapshot, the existing parked hydration builds single/dual/quad layouts with the preserved slot/order/ratio/active and Files state. No network worker, authentication, private-key read, command, old remote directory, process, SFTP or automatic recorder starts. Failed/blocked candidates show a typed manual review explanation; no automatic previous or partial restore. CLI SSH/Split routes remain unchanged. This synchronous constructor path does not query the gpui-component WindowState before the root plugin is installed. Final close-time snapshot completion remains separate. Tests use temporary native configuration metadata and synthetic rows only; no actual host, credential or executable access. Windows/macOS GUI acceptance and integrated build validation remain separate.

### Persistent recorder disk admission (core, not yet automatically armed)

The explicit saved `record_layouts` opt-in yields an opaque exact
`RecordingAuthority` only after `WorkspacePolicyStore::recording_authority`
verifies its whole observed policy. A desktop recorder must still be armed by
an explicit successful nonempty snapshot capture or an exact successful
parked restore, track the owner/window and accepted job sequence, and retain
unresolved receipts. The flag alone cannot arm a cold blank window. A
`RecordingWrite` is move-only and requires an existing nonempty exact
`LoadedWorkspace` baseline plus a validated nonempty proposed capture.
An unsupported-only/empty layout cannot replace a useful baseline; mixed
captures preserve their omitted count and are not eligible for automatic
partial startup restore.

The worker acquires the policy writer lock, verifies the exact revision and
flag, then acquires the sibling workspace.json writer lock and checks the
exact whole baseline. Both locks stay held during the existing atomic
snapshot persistence. The lock ordering is policy -> snapshot, while
ordinary writers acquire only their respective lock. A cooperating disable
or edit/revert winning before admission rejects the old authority; an
already admitted write can finish, never implicitly revives or retries.
This is cooperative locking, not protection against arbitrary filesystem
replacement by a noncooperating writer.

The typed outcome is Recorded (actual loaded document), NotAdmitted
(distinct policy/snapshot lock or exact-document failure; no snapshot write
by that job), or Unknown (any failure after admission, possibly published).
A missing worker receipt after dispatch is conservatively Unknown.
`confirmed_for` checks the exact submitted capture, including its capture
marker; UI ownership/sequence still must match. Neither known rejection nor
Unknown is authority to retry automatically. Retain actual receipt or
explicitly reconcile current disk state. The existing manual snapshot
and clear APIs retain their semantics. This slice neither starts workers
on launch nor changes final-close/UI behavior.

### Persistent recording desktop arming and preferences

The Workspace startup Preferences category now exposes both independent
opt-ins, each off by default. Restore still applies only at the next normal
launch; recording is armed only after a successful explicit current Save
or an exact nonempty normal parked restore. The latter compares actual
hydrated layout to the verified current baseline, ignoring only its
CleanExit/Checkpoint marker. No login, command, process or secret read
is triggered. Save and record this window only remains an independent
session authority, without changing the persistent preference.

One accepted background write at a time, 500 ms layout debounce, no blank or
unsupported-only overwrite. A mixed layout retains its omitted count.
Further writes are paused while no eligible tabs exist. Policy writes use
the exact authority core; local Preferences Apply retires the old authority
even if save is unconfirmed, and observing a changed policy revision also
retires it. Externally changed policy rejects the next attempted admission.
Previously accepted work is drained; an exact submitted/confirmed receipt
updates the baseline. Failure/unknown/disconnection is sticky and blocks
new recording/manual snapshot saves until explicit acknowledge and
successful disk reload. Reload confirms only the current disk read, not
whether an earlier unknown write succeeded; no automatic replay/rearm.
Stopping this window does not turn off the persisted preference.

Final-window close barrier and final CleanExit capture are separate pending
work. This slice does not claim close during a pending write is safe.

### Final-close desktop integration (source candidate)

Both the normal OS window-close callback and the existing explicit
dirty-draft/transfer-close callback now route through the same final snapshot
barrier. The prior window preflight is factored, not bypassed, and is run
again before actual window removal. Dirty confirmation freezes exact
window/epoch, tab/view/pane identities, layout slots and generations, editor
entity identities and acknowledged buffers before cancellation drains;
late changes require a fresh confirmation. During final recording, only
the exclusive final close surface with dedicated focus is rendered; all
existing background receipt polling continues. Repeated OS close cannot
alter the reviewed close. Window deactivation latches cancellation even
before the next regular poll.

The common actual checkpoint/final worker uses a never-reused local monotonic
write ticket; final close retains the exact accepted prior worker and
receives its real typed result first. An active recorder may submit one
CleanExit capture using its original session or persistent policy authority;
stopped/retired recorder only drains. An earlier sticky fault survives a
successful accepted checkpoint receipt. Empty/unsupported-only captures
do not overwrite useful history. The final worker uses the latest confirmed
whole document for CAS, not a new disk baseline. The final close review
checks the exact actual selected saved profiles, freezes the same capture
and all owner/dirty consent, reruns every original window preflight/close
guard and reads the bounded ordinary local snapshot afresh before removing
the window. No UI thread waits for a worker or performs the snapshot write;
the final metadata read is synchronous and bounded, like existing local
snapshot review.

Unknown/rejected results are not retried or considered success. An explicit
Return or Close without confirmed snapshot is available only after all
accepted writes are terminal; close without confirmation reruns the same
exact current review/guards. Observed review change requires Return and a
new review, not an old approval. Return stops recording, preserves unresolved
receipts until explicit acknowledgement/reload and never silently re-arms.
A CleanExit marker means a capture approved in an attempted close, not proof
the OS window exited. The reducer's standalone nine synthetic tests pass;
actual desktop wiring and consent/receipt model tests require integration
build/regression, and real GUI/platform behavior remains to be accepted.
