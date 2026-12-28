"""A deliberately layered FastAPI service: routes -> handlers -> services -> store.

The twin of the original's `demo/axum-server`: the same modules, functions and rules.
"""

import logging

import uvicorn

from . import routes
from .store import Store

log = logging.getLogger(__name__)


def main() -> None:
    logging.basicConfig(level=logging.INFO)

    app = routes.router(Store.seeded())
    log.info("listening")
    uvicorn.run(app, host="127.0.0.1", port=3000)


if __name__ == "__main__":
    main()
