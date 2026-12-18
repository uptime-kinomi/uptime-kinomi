Your own program (command)
==========================

A ``command`` notifier runs a program on the Pi for every message: a
script that sends a Signal message with ``signal-cli``, an SMS through a
modem, switches on a lamp, or anything else kinomi cannot do by itself.
Available since kinomi 1.6.

.. code-block:: toml
   :caption: notifications/signal.toml

   config_version = 1
   type = "command"
   events = ["down", "up", "gap"]

   [command]
   program = "scripts/signal.sh"
   args = ["+491701234567"]
   timeout = "30s"

The program must be allowed in ``kinomi.toml``, as for
:doc:`/monitors/command` (the same list, with the same rules and
warnings):

.. code-block:: toml
   :caption: kinomi.toml

   [commands]
   allow = ["scripts/signal.sh"]

The message
-----------

kinomi passes the message in environment variables, never as arguments,
so there is nothing to quote and nothing visible in ``ps``:

.. list-table::
   :header-rows: 1
   :widths: 30 70

   * - Variable
     - Example
   * - ``KINOMI_EVENT``
     - ``down``, ``up``, ``warn``, ``reminder`` or ``gap``
   * - ``KINOMI_MONITOR``
     - ``blog`` (the monitor ID; not set for ``gap``)
   * - ``KINOMI_NAME``
     - ``My blog``
   * - ``KINOMI_DETAIL``
     - ``HTTP 503``
   * - ``KINOMI_TIME``
     - ``2026-10-22T14:03:11Z`` (UTC)
   * - ``KINOMI_DOWN_FOR_S``
     - ``720``: how long it was down (``up``), is down (``reminder``), or
       kinomi was not running (``gap``); not set otherwise
   * - ``KINOMI_TITLE``
     - ``My blog is DOWN``
   * - ``KINOMI_TEXT``
     - ``DOWN: My blog (HTTP 503) at 2026-10-22 16:03 CEST``

Most scripts only need ``KINOMI_TEXT``. The arguments from ``args`` are
always the same, e.g. the recipient.

An example script
-----------------

.. code-block:: sh
   :caption: scripts/signal.sh

   #!/bin/sh
   # Sends kinomi's message with signal-cli to the number in $1.
   exec /usr/local/bin/signal-cli -a +491709876543 send -m "$KINOMI_TEXT" "$1"

Make it executable and private, then check the configuration:

.. code-block:: sh

   chmod 700 ~/.config/uptime-kinomi/scripts/signal.sh
   uptime-kinomi check-config

To try the script by hand, set the variable yourself:

.. code-block:: sh

   KINOMI_TEXT="test from kinomi" ~/.config/uptime-kinomi/scripts/signal.sh +491701234567

How it runs
-----------

* Without a shell, with an empty environment except ``PATH``,
  ``LC_ALL=C``, ``HOME`` and the variables above, in the directory ``/``,
  as kinomi's user (never as root).
* The output is thrown away. Write to a file of your own if you need a
  record.
* Exit code 0 means sent. Anything else counts as failed, and kinomi
  tries again after 5 and 30 seconds. If your program has already
  delivered the message before something else went wrong, let it exit 0,
  or the message is sent twice.
* After ``timeout`` (default 15 s, at most 60 s) the program and
  everything it started are stopped. Messages are sent one after the
  other, so a slow program delays the other notifiers.

Keys
----

.. list-table::
   :header-rows: 1
   :widths: 25 20 55

   * - Key
     - Default
     - Meaning
   * - ``program``
     - (required)
     - Absolute, or relative to the configuration directory. Must be
       allowed in ``[commands] allow``.
   * - ``args``
     - ``[]``
     - Fixed arguments, at most 32.
   * - ``timeout``
     - ``"15s"``
     - ``"1s"`` to ``"60s"``.

Messages you may see
--------------------

In the log, ``event=NOTIFY ... ok=false`` with:

.. list-table::
   :widths: 35 65

   * - ``exit 1`` (or another number)
     - The program reported an error. Run it by hand to see why.
   * - ``killed by signal 9``
     - The program was killed, e.g. by the system when memory ran out.
   * - ``timeout``
     - It took longer than ``timeout``.
   * - ``cannot start program``
     - The file is gone or no longer executable.
