---
name: weather
description: Get the current weather and a forecast. Use when the user asks about the weather, a forecast, or whether they need an umbrella.
requires:
  bins: [curl]
---

# Weather

Two services, no API key.

## wttr.in

The primary. It answers in plain text, in the location's own language, with
the current conditions and a three-day forecast:

```
curl -s "https://wttr.in/Amsterdam?format=3"
curl -s "https://wttr.in/Amsterdam?format=%l:+%c+%t+%h+%w"
```

`?format=3` gives one line: place, condition, temperature, feels-like and
wind. For a full forecast, fetch the page and read it.

For a location with a space, use the underscore form: `New_York`. For a
postal code, the `? postcode` form works.

## open-meteo

The fallback, and better for anything numeric — it returns JSON, so no
parsing of prose:

```
curl -s "https://api.open-meteo.com/v1/forecast?latitude=52.37&longitude=4.89&current=temperature_2m,relative_humidity_2m,precipitation,weather_code&daily=temperature_2m_max,temperature_2m_min,precipitation_sum&timezone=auto"
```

Coordinates come from the geocoding API:

```
curl -s "https://geocoding-api.open-meteo.com/v1/search?name=Amsterdam&count=1"
```

## Reading the result

- Temperature is in Celsius by default. Add `&temperature_unit=fahrenheit`
  to change it, and say which unit you used.
- Weather codes are WMO numbers. 0 is clear, 1-3 partly cloudy, 45-48 fog,
  51-67 drizzle and rain, 71-77 snow, 80-82 showers, 95-99 thunderstorms.
- Report the place as well as the reading. "18°C and raining in Amsterdam" is
  an answer; "18°C" is a number.
- If the service is unreachable, say so. A weather report that is silently
  wrong is worse than no weather report.
