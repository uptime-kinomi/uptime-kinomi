Your own program (command)
==========================

A ``command`` notifier runs a program on the Pi for every message: a
script that sends a message through Pushover (example below), an SMS
through a modem, switches on a lamp, or anything else kinomi cannot do by
itself.
Available since kinomi 1.6.

.. code-block:: toml
   :caption: notifications/sms.toml

   config_version = 1
   type = "command"
   events = ["down", "up", "gap"]

   [command]
   program = "scripts/sms.sh"
   args = ["+491701234567"]
   timeout = "30s"

The program must be allowed in ``kinomi.toml``, as for
:doc:`/monitors/command` (the same list, with the same rules and
warnings):

.. code-block:: toml
   :caption: kinomi.toml

   [commands]
   allow = ["scripts/sms.sh"]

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

An SMS through a USB modem with ``gammu-smsd`` (Debian package
``gammu-smsd``) reaches your phone even when the internet connection is
the thing that is down. kinomi's user needs write access to the SMS
queue of ``gammu-smsd`` (usually: membership in its group), and exit 0
means "queued", not "delivered":

.. code-block:: sh
   :caption: scripts/sms.sh

   #!/bin/sh
   # Sends kinomi's message as SMS to the number in $1.
   exec /usr/bin/gammu-smsd-inject TEXT "$1" -text "$KINOMI_TEXT"

Make it executable and private, then check the configuration:

.. code-block:: sh

   chmod 700 ~/.config/uptime-kinomi/scripts/sms.sh
   uptime-kinomi check-config

To try the script by hand, set the variable yourself:

.. code-block:: sh

   KINOMI_TEXT="test from kinomi" ~/.config/uptime-kinomi/scripts/sms.sh +491701234567

Pushover
--------

`Pushover <https://pushover.net>`_ is a paid push service whose
emergency messages repeat until someone acknowledges them. kinomi has no
notifier of its own for it; a script with ``curl`` does the job. The token
of your Pushover application and your user (or group) key go into a curl
config file, so they appear neither in the script nor in ``ps``:

.. code-block:: text
   :caption: secrets/pushover.curl (chmod 600)

   form-string = "token=your-application-token"
   form-string = "user=your-user-or-group-key"

.. code-block:: sh
   :caption: scripts/pushover.sh (chmod 700)

   #!/bin/sh
   # Sends kinomi's message to Pushover. $1: the priority, -2 to 2
   # (2: repeat every 60 s for up to an hour until acknowledged).
   priority=${1:-0}
   set -- --form-string "priority=$priority"
   if [ "$priority" = 2 ]; then
     set -- "$@" --form-string retry=60 --form-string expire=3600
   fi
   exec /usr/bin/curl --silent --fail --max-time 10 --output /dev/null \
     --config "$HOME/.config/uptime-kinomi/secrets/pushover.curl" \
     --form-string "title=$KINOMI_TITLE" --form-string "message=$KINOMI_TEXT" \
     "$@" https://api.pushover.net/1/messages.json

Two notifiers then give emergency alarms for ``down`` and normal messages
for the rest:

.. code-block:: toml
   :caption: notifications/pushover-alarm.toml

   config_version = 1
   type = "command"
   events = ["down", "reminder"]

   [command]
   program = "scripts/pushover.sh"
   args = ["2"]

.. code-block:: toml
   :caption: notifications/pushover.toml

   config_version = 1
   type = "command"
   events = ["up", "warn", "gap"]

   [command]
   program = "scripts/pushover.sh"

with ``allow = ["scripts/pushover.sh"]`` in ``[commands]`` and both IDs in
the monitors' ``notifications``. (With another configuration directory,
adjust the path of ``pushover.curl`` in the script.) The same pattern works for other services
with a simple web API.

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
