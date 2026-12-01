Domain monitors
===============

A ``domain`` monitor watches the registration of a domain and warns
before it expires. A forgotten renewal (an expired credit card, an old
e-mail address at the registrar) takes the website and the e-mail down
at once, and a domain that has expired can be gone for good after a few
weeks. Available since kinomi 1.3.

.. literalinclude:: /examples/catalog/monitors/domain-expiry.toml
   :language: toml
   :caption: monitors/domain-expiry.toml

kinomi asks the registry of the domain (for ``.org``, the Public Interest
Registry) when the registration ends, over RDAP, the successor of whois.
It reports:

* ✓ UP, ``expires 2027-08-13``, while it is more than 30 days away;
* ⚠ WARN, ``expires 2026-12-19, in 20 days``, within ``expiry_warn``;
* ✗ failure within ``expiry_fail``, once it has expired, or when the
  registry reports that the domain is about to be deleted or switched off
  (``status: redemption period``, ``status: client hold``, ...).

Most registrars renew automatically, so the expiry date usually moves on
by a year shortly before it is reached: then the monitor never warns.
If it does warn, check the renewal at your registrar.

Which name?
-----------

``name`` is the domain you registered, ``example.org``, not a host name
in it such as ``www.example.org`` (that gives ``domain not found``).
For an international domain name, use its ``xn--`` form, e.g.
``xn--bcher-kva.example`` for ``bücher.example``.

Countries without RDAP
----------------------

kinomi knows the RDAP servers of more than 1200 top-level domains from
IANA's list, built into every release. Some registries publish none:
``.de``, ``.eu``, ``.ch``, ``.at`` and ``.io``, among others (as of
November 2026). ``check-config`` then reports ``no RDAP server is known
for .de``. Others answer, but without an expiry date (``.nl``): the
monitor then fails with ``no expiry date``. DENIC (``.de``) and SIDN
(``.nl``) publish none because their domains do not expire while they are
paid: watch the invoices of your registrar instead.

If a registry has an RDAP server that is missing from IANA's list, give
it with ``server``:

.. code-block:: toml

   [domain]
   name = "example.io"
   server = "https://rdap.example-registry.io/"   # kinomi asks <server>domain/example.io

How often?
----------

Registration dates change rarely, and registries limit how often they
may be asked. So domain monitors check every 12 hours unless the file
sets ``interval`` (``[defaults]`` does not apply here), and at most once
an hour. ``retries = 0`` in the example makes a failure count at once:
with ``retries = 1``, it would take another 12 hours.

Keys
----

.. list-table::
   :header-rows: 1
   :widths: 25 20 55

   * - Key
     - Default
     - Meaning
   * - ``name``
     - (required)
     - The registered domain, e.g. ``example.org``.
   * - ``expiry_warn``
     - ``"30d"``
     - ⚠ WARN when the registration ends within this time; ``"0s"`` off.
   * - ``expiry_fail``
     - ``"7d"``
     - Failure when it ends within this time; ``"0s"`` off (an expired
       domain always fails).
   * - ``server``
     - from IANA's list
     - The RDAP server (base URL) of the registry.

The common keys (:ref:`common-keys`) apply, with ``interval`` defaulting
to ``"12h"`` (at least ``"1h"``).

Messages you may see
--------------------

.. list-table::
   :widths: 45 55

   * - ``expires 2027-08-13``
     - All good.
   * - ``expires 2026-12-19, in 20 days``
     - Renew soon (WARN or failure, see above).
   * - ``expired 2026-11-20``
     - The registration has ended.
   * - ``status: redemption period``, ``status: pending delete``
     - The domain has expired and will be deleted unless it is restored
       at the registrar (usually for a fee).
   * - ``status: client hold``, ``status: server hold``
     - The registrar or the registry has switched the domain off: it no
       longer resolves (often an unpaid invoice or a complaint).
   * - ``domain not found``
     - The registry does not know the name: not the registered domain
       (``www.``?), a typo, or not registered.
   * - ``no expiry date``
     - The registry's answer has no expiry date; this registry cannot be
       watched this way.
   * - ``RDAP 429``, ``RDAP 503``, ``timeout``, ``connection refused``
     - The registry's server refused or did not answer; usually
       temporary.
   * - ``RDAP: too many redirects``, ``RDAP: redirect to http``
     - The server sent kinomi elsewhere more than three times, or from
       https to an unencrypted http address.
