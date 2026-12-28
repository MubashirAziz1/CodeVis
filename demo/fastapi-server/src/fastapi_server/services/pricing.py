from ..error import Invalid

BULK_THRESHOLD = 10


def quote(sku: str, quantity: int) -> int:
    unit = unit_price(sku)
    subtotal = unit * quantity
    return apply_discount(subtotal, quantity)


def unit_price(sku: str) -> int:
    match sku:
        case "widget":
            return 1_250
        case "gadget":
            return 4_999
        case other:
            raise Invalid(f"unknown sku {other}")


def apply_discount(subtotal: int, quantity: int) -> int:
    if quantity >= BULK_THRESHOLD:
        return subtotal - bulk_discount(subtotal)
    else:
        return subtotal


def bulk_discount(subtotal: int) -> int:
    return subtotal // 10
