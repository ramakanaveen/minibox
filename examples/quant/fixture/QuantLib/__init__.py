"""A small *fixture* standing in for an organisation's internal pricing library.

It is not the public QuantLib package. It reads the market snapshot the
profile mounts at /input/market.json and returns rates as exact Decimals,
built from the strings stored in the snapshot.
"""

import json
from decimal import Decimal

SNAPSHOT = "/input/market.json"


class Curve:
    def __init__(self, currency, quotes):
        self.currency = currency
        self._quotes = quotes

    def getSpot(self, pair):
        try:
            return Decimal(self._quotes[pair])
        except KeyError:
            raise KeyError(f"no {pair} spot on the {self.currency} curve") from None


def getCurve(currency):
    with open(SNAPSHOT, encoding="utf-8") as f:
        market = json.load(f)
    try:
        return Curve(currency, market[currency])
    except KeyError:
        raise KeyError(f"no {currency} curve in the snapshot") from None
