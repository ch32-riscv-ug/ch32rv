"""Start a command some seconds late, on the same stdin/stdout: delay.py <seconds> <command> [args]"""
import subprocess
import sys
import time

time.sleep(float(sys.argv[1]))
sys.exit(subprocess.call(sys.argv[2:]))
