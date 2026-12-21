# Offline account provisioning

On Unix, stop the daemon, then run the command as the same service user,
with the same config and state directory as the daemon:

```sh
snip-sync provision-account --output /private/new-account.key
```

The configured SQLite database must already exist and be specified as an
ordinary file path. The command takes the same local singleton lock as the
daemon. The destination must be new and should be inside a private directory
on a trusted filesystem. It is created with permissions no broader than 0600,
never overwritten, and the key is not printed. If provisioning fails, discard
any output file. Pass the key only through an approved secret delivery and
storage channel. Restart the daemon under its usual configuration; this
command does not open public enrollment.

For a fresh client sync profile, transfer the key through an approved secret
channel, then use the existing-account command (not `snp register`):

```sh
snp join --server https://sync.example.com < /private/new-account.key
```

Join checks the account against that endpoint before saving, stores the key
in a dedicated OS keychain entry, and refuses to overwrite an existing
`sync.toml`. The keychain is required; there is no plaintext fallback.
Once verified, securely remove the delivery copy per your policy. A plain
HTTP endpoint is accepted only on a numeric loopback address for local
testing. A public service still needs its own signup and credential delivery
process; this command does not expose an enrollment endpoint.
