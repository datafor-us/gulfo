import { usePane, usePlaceValues } from '@gulfo/explorer';

/** An example of a component of your own: it follows what the page shows. */
export function Notes() {
  const { state } = usePane();
  const values = usePlaceValues();
  return (
    <div style={{ fontSize: 13 }}>
      <p>{state?.array?.title}</p>
      {values.length ? (
        <ul>
          {values.map((v) => (
            <li key={`${v.place} ${v.pane}`}>
              {v.place}: {v.text}
            </li>
          ))}
        </ul>
      ) : (
        <p>Click the map to see values here.</p>
      )}
    </div>
  );
}
