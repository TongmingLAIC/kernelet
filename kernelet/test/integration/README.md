# Asterinas integration tests

From `kernelet/`, use `make asterinas-test` for one- and two-vCPU isolation and `make asterinas-console-test` for interactive console handling. The Python and shell checkers accept `--help`.

`prepare-local-images.py` creates images with misaligned, reversed, or executable CPU-local template bounds. The static checker and the integration runner must reject all three before creating a sandbox. Run the script with `--help` for its interface.
