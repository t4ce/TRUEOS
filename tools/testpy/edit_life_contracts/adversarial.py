"""Run encoder, canonical division and CPU Life over one adversarial viewport table."""

from . import division, encoder, model


def main() -> None:
    division.main()
    encoder.run()
    model.run(adversarial=True, only_adversarial=True)
