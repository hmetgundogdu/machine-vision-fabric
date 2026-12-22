# Remote access

`mvf-agent`, one service per PC that starts and manages every line, is step 6 of
[issue #40](https://github.com/hmetgundogdu/machine-vision-fabric/issues/40) and does not exist yet.

Today one runtime serves one authenticated local management endpoint:

- [management protocol](../protocol/management-v1.md) and `mvf manage`;
- `mvf-remote`, a mutual-TLS relay for one runtime;
- `mvf-egress`, a live stream for viewers ([protocol](../protocol/egress-v2.md)).
