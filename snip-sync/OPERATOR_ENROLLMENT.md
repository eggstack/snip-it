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

This is an operator path for creating a server account, not a complete
first-party signup flow. The stock `snp register` creates a new account and
does not import this credential. Do not paste the key into arguments or
a plaintext sync config. A supported client import that uses the OS
keychain is required before this can serve as stock-client hosted onboarding.
