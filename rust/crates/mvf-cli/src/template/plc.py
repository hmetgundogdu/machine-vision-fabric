"""Stands in for the PLC: it only writes the decision to the log."""
from mvf_sdk import node, log, Result


@node
def plc(result: Result) -> None:
    log("{} (score {:.2f})".format("OK" if result.ok else "REJECT", result.score))