import { Badge, Button, useExplorer, usePlaceValues, useView } from '@gulfo/explorer';

const STATIONS: { name: string; at: [number, number] }[] = [
  { name: 'Harbor mouth', at: [8.03, 54.11] },
  { name: 'Old ferry', at: [8.16, 54.13] },
  { name: 'Mill bridge', at: [8.3, 54.1] },
];

const near = (a: [number, number], b: [number, number]) => Math.hypot(a[0] - b[0], a[1] - b[1]) < 1e-4;

/** Places that the group often looks at, and the values there. */
export function Stations() {
  const explorer = useExplorer();
  const pins = useView((v) => v.pins);
  const values = usePlaceValues();
  return (
    <>
      <ul className="stations">
        {STATIONS.map(({ name, at }) => {
          const pin = pins.find((p) => near(p.at, at));
          return (
            <li key={name}>
              <button type="button" aria-pressed={!!pin} onClick={() => void explorer.setPlaces([at])}>
                {pin && pins.length > 1 && <Badge slot={pin.slot} />}
                {name}
              </button>
              <span>{values.find((v) => v.pin === pin && v.pane === 0)?.text}</span>
            </li>
          );
        })}
      </ul>
      <Button variant="outline" size="sm" onClick={() => void explorer.setPlaces(STATIONS.map((s) => s.at))}>
        Compare all
      </Button>
    </>
  );
}
