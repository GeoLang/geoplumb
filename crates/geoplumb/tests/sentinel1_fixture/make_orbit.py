# usage: python make_orbit.py <AUX_POEORB file>
# cuts orbit.EOF beside this script from S1A_OPER_AUX_POEORB_OPOD_20251114T070406_V20251024T225942_20251026T005942.EOF of
# https://s1-orbits.s3.us-west-2.amazonaws.com/AUX_POEORB/, the state vectors around the product of make_sentinel1.py
import re
import sys
from pathlib import Path

text = Path(sys.argv[1]).read_text()
start, end = "UTC=2025-10-25T17:22", "UTC=2025-10-25T17:26"
vectors = re.findall(r"      <OSV>.*?</OSV>\n", text, re.DOTALL)
kept = [vector for vector in vectors if start <= re.search(r"UTC=[^<]*", vector)[0] <= end]
before, after = text.split(vectors[0])[0], text.split(vectors[-1])[1]
before = before.replace(f'count="{len(vectors)}"', f'count="{len(kept)}"')
(Path(__file__).parent / "orbit.EOF").write_text(before + "".join(kept) + after)
