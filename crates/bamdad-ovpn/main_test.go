package main

import "testing"

func TestParseDarwinNetstatCounters(t *testing.T) {
	output := `Name       Mtu   Network       Address            Ipkts Ierrs     Ibytes    Opkts Oerrs     Obytes  Coll
lo0        16384 <Link#1>                        1234     0     987654     1234     0     987654     0
utun3       1500 <Link#12>                       128      0       4096       96     0       2048     0
utun3       1500 10.8.0.1     10.8.0.2            128      0       4096       96     0       2048     0
`
	down, up := parseDarwinNetstat("utun3", output)
	if down != 4096 || up != 2048 {
		t.Fatalf("counters = (%d,%d), want (4096,2048)", down, up)
	}
	if down, up := parseDarwinNetstat("utun9", output); down != 0 || up != 0 {
		t.Fatalf("missing interface counters = (%d,%d), want (0,0)", down, up)
	}
}
