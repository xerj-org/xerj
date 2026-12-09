"""Grader for ref_code/p1_lsm_blob_gc: python3 p1_lsm_blob_gc.py <run_tree> -> JSON {"pass": ...}."""
import os, sys
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from ref_port_lib import main
main("p1_lsm_blob_gc")
