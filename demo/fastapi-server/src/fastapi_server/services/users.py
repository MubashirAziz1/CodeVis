import logging

from ..error import Invalid, NotFound
from ..models import NewUser, User, UserId
from ..store import Store
from . import validation

log = logging.getLogger(__name__)


async def find_user(store: Store, id: UserId) -> User:
    user = await store.user(id)
    if user is None:
        raise NotFound("user")
    return user


async def register(store: Store, input: NewUser) -> User:
    name = validation.normalize_name(input.name)
    email = validation.normalize_email(input.email)
    if await store.email_taken(email):
        raise Invalid(f"{email} is already registered")
    user = await store.insert_user(name, email)
    log.info("registered user %s", user.id)
    return user
