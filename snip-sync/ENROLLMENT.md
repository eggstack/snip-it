# Enrollment policy

The default private/self-hosted profile keeps existing registration behavior.
Set `SNIP_SYNC_OPEN_REGISTRATION=false` to close new registration after a
private deployment has been provisioned. Existing account keys keep working.

For a hosted instance set `SNIP_SYNC_HOSTED=true` before startup. New
registration is then closed unless `SNIP_SYNC_OPEN_REGISTRATION=true` is
explicitly set. An existing positive registration rate limit does not open
hosted enrollment. Both switches accept the same boolean syntax as the
other daemon switches, and invalid values fail startup. With registration
open, the existing per-peer and global ceilings still apply.
Set the switches in the daemon's supervisor environment and restart after
a change.

This only controls enrollment. It does not create an invitation or provisioning
flow, change credentials, enable TLS, or impose storage quotas. Hosted
onboarding still requires a separate provisioner; do not enable open
public registration simply to provision a hosted account.
