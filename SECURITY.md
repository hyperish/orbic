# Security policy

## Supported versions

orbic is a 0.x preview. It has not been reviewed for production use.

| Version | Security fixes |
|---|---|
| Latest 0.1.x release | Yes |
| Earlier 0.1.x releases, 0.1.0-alpha.*, 0.0.1-alpha.0 | No |

hyve, orbic and serge are released together at the same version and pin each
other exactly, so moving to a release with a fix means upgrading all three
together. See [CHANGELOG.md](CHANGELOG.md).

## Reporting a vulnerability

Do not open a public issue or pull request for a vulnerability.

Use GitHub's private vulnerability reporting: the Security tab of this
repository, Report a vulnerability.

If the problem is in hyve or serge rather than orbic, report it in that
repository instead.

Include what you can of the following:

- the affected crate or crates and their version, or the commit;
- the Cargo features and the database (PostgreSQL or SQLite) in use;
- what an attacker can do, and under which configuration;
- steps or a small program that reproduce it;
- any fix or workaround you know of.

## What to expect

- There is no bug bounty.
- The code has had no security audit.
