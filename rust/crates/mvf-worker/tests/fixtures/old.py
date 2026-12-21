"""An analyzer from before `run_node`: it does not announce the `inputs` feature."""
from mvf_sdk import analysis, run_analyzer

run_analyzer("t.old", lambda payload, meta: analysis(value={}))
