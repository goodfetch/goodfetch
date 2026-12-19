"""The Proving ground `goodfetch-test-env --proving-ground <seed>` starts (ADR 0063).

It holds what a test needs to reach the Proving ground with no setup of its
own (ADR 0059): its address, version and seed, the `resolve` mapping of every
host name it serves to loopback, the file of its certificate authority, and
its network fixtures. Python reads what the Rust setup started, and starts
nothing. Its routes come from `test-support/fixtures/proving-ground/routes.json`,
which `xtask codegen` writes from the Proving ground's own interface.
"""

import http
import http.client
import json
import urllib.request
from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import Self, cast

from goodfetch_test_support.generated.result_document import OracleAnswer
from goodfetch_test_support.schemas import shared_fixture, validate


class ProvingGroundUnseeded(Exception):
    """A test took `proving_ground` without overriding `proving_ground_seed`."""


class OracleRefused(Exception):
    """The Proving ground's oracle gave no answer to a submission."""


@dataclass(frozen=True)
class ProxyCredentials:
    """A forward proxy's Basic credentials, derived from the seed."""

    username: str
    password: str


@dataclass(frozen=True)
class ProvingGroundFixtures:
    """The network fixtures `serve` starts beside its pages."""

    proxies: Mapping[str, str]
    """Each forward proxy's address, by name: `open`, `refusing_tunnels`,
    `down` and one per proxy kind."""
    proxy_credentials: ProxyCredentials
    """The credentials the authenticated proxies accept."""
    dns: str
    """The DNS fixture's UDP address."""
    target: str
    """The watched target's address, which answers `200 reached`."""
    connections: str
    """The URL of the connection record: every connection accepted and every
    relay a proxy made."""


@dataclass(frozen=True)
class ProvingGround:
    """A started Proving ground, as `goodfetch-test-env` describes it."""

    address: str
    """The address it answers on, such as `127.0.0.1:51234`."""
    version: str
    """Its version, `<workspace version>+<commit>`."""
    seed: int
    """The seed every page and expected result comes from."""
    resolve: Mapping[str, str]
    """Every host name it serves but the multi-domain site's
    `polite-<d>.localhost` names, mapped to the IP of its address."""
    ca: Path
    """The file of its certificate authority, as PEM, in the test's folder."""
    fixtures: ProvingGroundFixtures
    """The addresses of its network fixtures."""

    @classmethod
    def from_json(cls, value: object) -> Self:
        """Reads the description's `proving_ground`, already checked by its schema."""
        fields = cast("dict[str, object]", value)
        fixtures = cast("dict[str, object]", fields["fixtures"])
        credentials = cast("dict[str, str]", fixtures["proxy_credentials"])
        return cls(
            address=cast("str", fields["address"]),
            version=cast("str", fields["version"]),
            seed=cast("int", fields["seed"]),
            resolve=dict(cast("dict[str, str]", fields["resolve"])),
            ca=Path(cast("str", fields["ca"])),
            fixtures=ProvingGroundFixtures(
                proxies=dict(cast("dict[str, str]", fixtures["proxies"])),
                proxy_credentials=ProxyCredentials(
                    username=credentials["username"],
                    password=credentials["password"],
                ),
                dns=cast("str", fixtures["dns"]),
                target=cast("str", fixtures["target"]),
                connections=cast("str", fixtures["connections"]),
            ),
        )

    def url(self, host: str, path: str) -> str:
        """The HTTP URL of `path` on its page host `host`, such as `fetch-edge.test`."""
        port = self.address.rpartition(":")[2]
        return f"http://{host}:{port}{path}"

    def start_url(self, task: str) -> str:
        """The URL its task `task` starts at, read from its task list; it blocks."""
        tasks = f"http://{self.address}{proving_ground_routes().tasks}"
        with urllib.request.urlopen(tasks) as answer:
            listed = cast("dict[str, list[dict[str, str]]]", json.load(answer))
        return next(
            entry["start_url"] for entry in listed["tasks"] if entry["id"] == task
        )

    def observations(self) -> dict[str, object]:
        """What it has observed so far, read from its connection record; it blocks.

        Every request its page hosts received, under `requests`, and the
        connection record, its proxies' `relays` among it.
        """
        with urllib.request.urlopen(self.fixtures.connections) as answer:
            return cast("dict[str, object]", json.load(answer))

    def judge(self, submission: Mapping[str, object]) -> OracleAnswer:
        """Its oracle's answer to `submission`, checked against its schema first.

        It blocks.

        Raises:
            SchemaError: The submission does not match its schema.
            OracleRefused: The oracle gave no answer.
        """
        validate(submission, "proving-ground-oracle-submission.schema.json")
        host, port = self.address.rsplit(":", 1)
        connection = http.client.HTTPConnection(host, int(port), timeout=30)
        try:
            connection.request(
                "POST",
                proving_ground_routes().oracle,
                json.dumps(submission),
                {"Content-Type": "application/json"},
            )
            response = connection.getresponse()
            body = response.read().decode("utf-8", errors="replace")
        finally:
            connection.close()
        if response.status != http.HTTPStatus.OK:
            message = f"the Proving ground's oracle answered {response.status}: {body}"
            raise OracleRefused(message)
        answer: object = json.loads(body)
        if not isinstance(answer, dict) or not {"outcome", "task"} <= answer.keys():
            message = "the Proving ground's oracle answered no outcome"
            raise OracleRefused(message)
        return OracleAnswer.model_validate(answer)


@dataclass(frozen=True)
class ProvingGroundRoutes:
    """The paths of the Proving ground's own routes.

    They are served on its bound address rather than on a page family's host.
    """

    tasks: str
    """`GET`: the task list."""
    oracle: str
    """`POST`: judges a tool's result for one task."""
    time_step: str
    """`PUT`: the time step its pages answer at from now on."""
    observations: str
    """`GET`: every request its page hosts received, and the connection record."""
    client_certificate: str
    """`GET`: the client certificate its mutual-TLS hosts accept."""
    client_key: str
    """`GET`: that certificate's private key."""
    article_answers: str
    """`GET <path>/<size>`: the right answer of each page of the article site."""


def proving_ground_routes() -> ProvingGroundRoutes:
    """The Proving ground's routes, read from the committed shared fixture."""
    routes = cast(
        "dict[str, str]",
        shared_fixture(
            "proving-ground/routes.json", "proving-ground-routes.schema.json"
        ),
    )
    return ProvingGroundRoutes(**routes)
