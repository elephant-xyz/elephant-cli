import os


def camoucat_path(download_if_missing=True):
    assert not download_if_missing, "a missing browser must not be downloaded"
    if os.environ.get("CAMOUCAT_MISSING"):
        raise RuntimeError("Camoucat is not installed. Please run `camoucat fetch` to install.")
