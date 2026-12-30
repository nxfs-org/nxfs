# Security policy

## Reporting a vulnerability

Please do not report security vulnerabilities in public issues. This applies to any defect
that could be exploited by an attacker, for example one that discloses encrypted data or
keys, writes outside the volume, or allows a crafted image to compromise a program or the
kernel.

Report it by e-mail to <hello@nxfs.org> with "security" in the subject line. Please include:

- the version (`nxfs version`);
- the steps to reproduce the problem;
- a sample image, if available.

Do not send real data, passphrases or keys.

Every report receives a reply. Reporters are credited in the fix on request. NXFS is
maintained by a single developer, so no fixed response time can be guaranteed.

## Supported versions

Security fixes are provided for the latest version only. NXFS is alpha software: its
encryption has not been audited by an independent party, and the Linux kernel module is
experimental and must not be used for production data.

## Data loss

Defects that cause data loss or corruption without a security impact are treated with the
same priority. Please report them in the public issue tracker.
