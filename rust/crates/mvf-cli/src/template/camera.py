"""A simulated camera: bright and dark 64x48 frames in turn. Replace it with the real one."""
import time

from mvf_sdk import node, Image


@node
def camera(fps: float = 2.0):
    number = 0
    while True:
        value = 220 if number % 2 == 0 else 30
        yield Image(bytes([value]) * (64 * 48), width=64, height=48)
        number += 1
        time.sleep(1 / fps)