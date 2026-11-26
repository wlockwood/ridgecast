# Security policy

RidgeCast is a local desktop application that downloads and parses map, terrain, land-cover, FCC, and user-configured node-source data. Security reports involving malformed input, unsafe file handling, network behavior, or unintended disclosure of local data are welcome.

## Reporting a vulnerability

Do not open a public issue for an undisclosed vulnerability. Use the repository host’s private vulnerability-reporting feature when available, or contact the maintainer privately through the repository profile.

Include:

- the affected version or commit
- operating system and architecture
- reproduction steps or a minimal input
- expected and observed behavior
- potential impact

Please avoid including real FCC licensee addresses, private network exports, credentials, or other sensitive data in a report.

## Scope notes

Downloaded third-party data is cached locally. FCC ULS records can contain public mailing addresses. RidgeCast does not provide authentication or multi-user isolation, so anyone with access to the same operating-system account may be able to read its cache and working-directory files.
