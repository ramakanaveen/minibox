import QuantLib as qlib


def main(params):
    notional = params["notional"]
    curve = qlib.getCurve("EUR")
    spot = curve.getSpot("EURUSD")
    return {"USDNotional": str(notional * spot)}
