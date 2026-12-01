Tag monitors
============

A ``tag`` monitor stands for all monitors with a tag: it is DOWN as soon
as one of them is DOWN. Use it where one line should answer "does it
work?", e.g. on a public page for the customers of a shop, which needs a
web server, an API and a database. They see whether the shop works, not
which part failed. Available since kinomi 1.3.

.. literalinclude:: /examples/catalog/monitors/shop-all.toml
   :language: toml
   :caption: monitors/shop-all.toml

The members are the monitors with ``tags = ["shop"]``:

.. literalinclude:: /examples/catalog/monitors/database.toml
   :language: toml
   :caption: monitors/database.toml (one of the members)

On the public page, list the tag monitor instead of its members:

.. literalinclude:: /examples/catalog/pages/shop.toml
   :language: toml
   :caption: pages/shop.toml

A private page with ``monitors = ["*"]`` still shows every member.

The state
---------

.. list-table::
   :header-rows: 1
   :widths: 30 70

   * - Tag monitor
     - When
   * - ✗ DOWN
     - At least one member is DOWN: ``1 of 3 down: PostgreSQL``.
   * - ⚠ WARN
     - No member is DOWN, at least one is WARN: ``1 of 3 warn: API``.
   * - ✓ UP
     - All others: ``3 of 3 up``. A member that is PENDING (failed, but
       has retries left) counts as up.
   * - ⚙ MAINTENANCE
     - Every member (with a result) is in a maintenance window, or the
       tag monitor is in one of its own. No notifications then.

Members in a maintenance window, and members that have no result yet,
do not count (``2 of 2 up, 1 in maintenance``). The message names at most
three members (fewer if their names are long). Like every message, it is only shown on private pages and
in notifications.

The tag monitor follows its members at once: it is not checked on its
own, kinomi works out its state whenever a member has a new result. Its
``interval`` (``[defaults]`` applies) decides how often the state is
written down when it does not change, for the history bar on the pages;
a new message with the same state (a second member DOWN) also waits for
that. After kinomi starts, the tag monitor waits until every member has a
result, at most one ``interval``; after a restart, the members' states
from before it count.

Which monitors are members
--------------------------

Every enabled monitor whose ``tags`` contain the tag, except other tag
monitors. A tag monitor's own ``tags`` only put it on pages or into
maintenance windows. If no monitor has the tag, ``check-config`` warns and
the tag monitor stays at "no data".

Notifications
-------------

A tag monitor sends notifications like any other monitor. To be told
once per outage instead of once per broken part, set ``notifications`` on
the tag monitor and ``notifications = []`` on its members.

Keys
----

.. list-table::
   :header-rows: 1
   :widths: 25 20 55

   * - Key
     - Default
     - Meaning
   * - ``tag``
     - (required)
     - The tag of the monitors it stands for.

Of the common keys (:ref:`common-keys`), ``retries`` and ``timeout`` have
no effect (the members have their own retries); setting them warns.
