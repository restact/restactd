// meta:config (FUNCTION, GET) — bound to the fixed `meta` object. Returns the
// world config and also carries meta's declared property ACLs (set via
// PUT /v1/meta:config/props in seed.sh). `spawn`/`firstRoom` are public; `secret`
// is read:[role:wizard], so `gp('secret')` returns the value for a wizard caller
// and null for everyone else — the per-property read ACL is enforced by the host
// inside the verb exactly as it is on the data plane (ADR-0020/0023).
function invoke(input) {
  return {
    spawn: gp('spawn'),
    firstRoom: gp('firstRoom'),
    secret: gp('secret'),        // null unless the caller is role:wizard
    youAreWizard: (function () { try { return caller.roles().indexOf('wizard') >= 0; } catch (e) { return false; } })(),
  };
}
