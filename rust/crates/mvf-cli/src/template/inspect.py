from mvf_sdk import node, Image, Result


@node
def inspect(image: Image, threshold: float = 0.8) -> Result:
    score = float(image.numpy().mean()) / 255
    return Result(ok=score > threshold, score=score)