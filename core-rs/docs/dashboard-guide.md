# Castellan dashboard guide

This file is the reference for writing dashboards, by hand or through MCP
(the `get_dashboard_guide` tool returns exactly this text).

A dashboard is a plain HTML fragment. You describe behaviour with
`data-castellan-*` attributes; Castellan's own runtime does the rest. Your own
scripts, event handlers, external resources, links and `id`/`name` attributes
are removed.

## Authoring through MCP

1. `list_sites`, then `list_entities` with a `site_id` (filter with `domain` or
   `q`) to find entity IDs. Never guess an entity ID.
2. Write the HTML using the elements below.
3. `create_dashboard`, or `update_dashboard` with the current
   `expected_revision`. Sharing with others needs
   `acknowledge_data_disclosure=true` from a trusted admin: literal text in the
   HTML is visible to everyone who can open the dashboard.

## Entity references

An entity is written `domain.object`, for example `sensor.kitchen_temp`. If
several sites have the same ID, write `site_id:domain.object`. Each viewer only
receives values their bucket roles allow. One dashboard may bind up to 256
entities.

## Widgets

```html
<section data-castellan-widget="card" data-castellan-label="Kitchen">
  <div data-castellan-widget="tile" data-castellan-entity="sensor.kitchen_temp"
       data-castellan-decimals="1" data-castellan-warn-above="26"></div>
  <div data-castellan-widget="gauge" data-castellan-entity="sensor.humidity"
       data-castellan-min="0" data-castellan-max="100"></div>
  <div data-castellan-widget="toggle" data-castellan-entity="light.kitchen"
       data-castellan-label="Ceiling"></div>
</section>
```

| Widget | Shows |
|---|---|
| `tile` | Name, value and unit |
| `gauge` | Value with a bar between `data-castellan-min` and `-max` (default 0 to 100) |
| `toggle` | On/off button for `switch`, `light`, `fan` and `input_boolean` |
| `history` | A 24 h or 7 d chart |
| `cycle` | Billing-period totals and a forecast |
| `list` | All entities matching a filter |
| `slider` | Brightness of a `light`, or target temperature of a `climate` entity |
| `card` | A titled group of widgets |

`data-castellan-label` sets the name; without it the Home Assistant name is used.
Tiles, gauges and list rows show numeric energy states in `Wh`, `kWh` or `MWh`
in a readable unit, moving upward at 1000 (for example `1256186 Wh` becomes
`1.26 MWh`) with 1 decimal for `kWh` and 2 for `MWh`; otherwise
`data-castellan-decimals` applies. History Min/max summaries keep raw values
and name the unit. `data-castellan-warn-above`, `-warn-below`,
`data-castellan-min`, `-max` and `data-castellan-show-when` stay in the sensor's
own value and unit.

## Display conversion and units

```html
<div data-castellan-widget="tile" data-castellan-entity="sensor.gas_m3"
     data-castellan-multiply="10.713" data-castellan-unit="kWh"
     data-castellan-decimals="1"></div>
```

`data-castellan-multiply` multiplies a numeric state by a fixed factor for
display, for example a gas meter in m³ shown as `kWh` with `10.713`.
`data-castellan-decimals` rounds the multiplied result; without it a plain
numeric string is shown. `data-castellan-unit` replaces the Home Assistant unit
text on tiles and gauges and appends its text (after a space) to plain state
bindings. Both attributes apply to tile and gauge state values, including an
explicit `data-castellan-field="state"`, and to plain state bindings; other
fields are left unchanged, and list rows and history charts keep raw values and
units. This is display-only: warnings, `data-castellan-min`/`-max`, show-when
conditions, gauge bars, history and actions still use the raw state and unit.
With `data-castellan-multiply` the automatic Wh/kWh/MWh energy conversion is
skipped.

## History

```html
<div data-castellan-widget="history" data-castellan-entity="sensor.kitchen_temp"
     data-castellan-range="7d"></div>
```

Numbers are drawn as a line (averages, gaps while unavailable), other states
as a timeline. For numbers Home Assistant has statistics for, the chart uses
its pre-computed 5-minute averages over `24h` and hourly averages over `7d`
(totals such as energy counters show the value at the end of each period),
so the newest values can be missing from the chart for up to 5 minutes or an
hour; otherwise it falls back to raw history (time-weighted averages). Ranges
are `24h` (default) and `7d`; Home Assistant keeps about 10 days unless
configured otherwise. Tiles and gauges also have a History button and open it
on tap; add `data-castellan-history="off"` to turn that off. Viewers only get
history for entities they may see.

## Billing periods

```html
<div data-castellan-widget="cycle" data-castellan-entity="sensor.gas_m3"
     data-castellan-cycle-start="06-13" data-castellan-multiply="10.713"
     data-castellan-unit="kWh" data-castellan-decimals="1"></div>
```

`data-castellan-cycle-start` is a strict `MM-DD` date in UTC. The widget shows
the current period total (from that date to now), the previous full period
total (the same date range one year earlier), and a forecast for the current
period based on the previous period's shape over the same elapsed time (or a
linear extrapolation when the previous period is fully covered but that
total or its elapsed part is zero). When previous or current history is missing
or partial, the affected rows are shown as unavailable instead of a made-up
number. The forecast row also shows the signed percent difference from the previous period
with `castellan-cycle-up` or `castellan-cycle-down`. Labels default to
"Current period", "Previous period" and "Forecast" and can be changed with
`data-castellan-label-current`, `data-castellan-label-previous` and
`data-castellan-label-forecast`. `data-castellan-multiply`,
`data-castellan-unit` and `data-castellan-decimals` format the displayed
values like tiles; calculations use the raw statistics. Only entities bound in
the dashboard and visible to the viewer are read, from Home Assistant's
long-term statistics. Cycle widgets are read-only and have no history button.

## Sliders

```html
<div data-castellan-widget="slider" data-castellan-entity="light.kitchen"></div>
<div data-castellan-widget="slider" data-castellan-entity="climate.living_room"></div>
```

Sliders need the `interacter` role and send the value when released. Limits are
enforced by the server: brightness 1 to 100 %; temperature in steps of 0.5
within 5 to 30 °C (41 to 86 °F), narrowed by the thermostat's own range.
Thermostats with separate low and high targets are read-only. Use a `toggle`
to switch a light off.

## Self-filling lists

```html
<div data-castellan-widget="list" data-castellan-label="Lights on"
     data-castellan-list="domain=light state=on"></div>
<div data-castellan-widget="list" data-castellan-label="Low batteries"
     data-castellan-list="domain=sensor device_class=battery below=20"></div>
```

`data-castellan-list` is space-separated `key=value` words. `domain` is
required; `state`, `device_class`, `above`, `below` and `site` (a site ID)
narrow it. A misspelled word disables the list. Each viewer sees only their own
entities, sorted by name, at most 50 rows with the total in the title. A
dashboard may have 8 different lists. Lists are read-only and refresh about
every 10 seconds; unavailable entities are left out.

## Warnings and old values

`data-castellan-warn-above`, `-warn-below` (numbers) and `-warn-state`
(comma-separated states) highlight a widget or bound element. Values that are
unavailable, offline or cut off from Castellan are dimmed automatically. Style
`[data-castellan-alert]` and `[data-castellan-status]` to change the look.

## Plain bindings

```html
<p>Outside: <span data-castellan-entity="sensor.outside"
   data-castellan-decimals="1">-</span></p>
<button data-castellan-entity="switch.pump" data-castellan-action="turn_off">Stop pump</button>
<p data-castellan-message-for="switch.pump"></p>
```

`data-castellan-field` selects `state`, `friendly_name`, `last_updated` or
`attributes.<key>`. Button actions are `toggle`, `turn_on` and `turn_off`.

## Dynamic layout

### Show by value

```html
<div data-castellan-show-when="binary_sensor.window = on">Window open!</div>
<div data-castellan-show-when="sensor.kitchen_temp > 26">Too warm.</div>
```

The form is `entity operator value`, with spaces. Operators: `=`, `!=`, `>`,
`>=`, `<`, `<=` (the last four compare numbers). The element is hidden while the
value is unavailable or not visible to the viewer. Hiding is layout only, never
access control.

### Show by click

```html
<button data-castellan-toggle-section="details">Details</button>
<div data-castellan-section="details">Hidden until the button is used.</div>
```

Add `data-castellan-open` to a section to start it open.

### Tabs

```html
<div data-castellan-tabs>
  <section data-castellan-tab="Upstairs">...</section>
  <section data-castellan-tab="Garden">...</section>
</div>
```

### Collapsible cards

Add `data-castellan-collapsible` to a card with a label. It starts closed; use
`data-castellan-collapsible="open"` to start open.
