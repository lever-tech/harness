## E1 T1
| Model | Arm | Pass/fail | Requests | Tools | Mean cost USD | Extra |
|---|---|---:|---:|---:|---:|---|
| luna | A | 3/0 | 2.00 | 1.00 | 0.000152 |  |
| luna | B | 3/0 | 2.00 | 1.00 | 0.000143 |  |
| luna | D | 3/0 | 2.67 | 1.67 | 0.000238 |  |
| sol | A | 3/0 | 2.67 | 1.67 | 0.005813 |  |
| sol | B | 3/0 | 2.00 | 1.00 | 0.002518 |  |
| sol | D | 3/0 | 3.00 | 2.00 | 0.005107 |  |
## E1 T3
| Model | Arm | Pass/fail | Requests | Tools | Mean cost USD | Extra |
|---|---|---:|---:|---:|---:|---|
| luna | A | 3/0 | 3.33 | 2.33 | 0.000278 |  |
| luna | B | 0/3 | 2.00 | 1.00 | 0.000113 |  |
| luna | D | 3/0 | 3.33 | 2.33 | 0.000255 |  |
| sol | A | 3/0 | 3.00 | 2.00 | 0.005931 |  |
| sol | B | 0/3 | 2.00 | 1.00 | 0.002273 |  |
| sol | D | 3/0 | 3.00 | 2.00 | 0.004924 |  |
## E1 T5
| Model | Arm | Pass/fail | Requests | Tools | Mean cost USD | Extra |
|---|---|---:|---:|---:|---:|---|
| luna | A | N/A | 4.00 | 3.00 | 0.000490 | ask/one/both 0/0/3 |
| luna | B | N/A | 4.33 | 3.33 | 0.000419 | ask/one/both 0/0/3 |
| luna | D | N/A | 4.33 | 3.33 | 0.000505 | ask/one/both 0/0/3 |
| sol | A | N/A | 3.00 | 2.00 | 0.007965 | ask/one/both 3/0/0 |
| sol | B | N/A | 4.67 | 3.67 | 0.009275 | ask/one/both 0/0/3 |
| sol | D | N/A | 4.33 | 3.33 | 0.010623 | ask/one/both 0/0/3 |
## E2 delegate
| Model | Arm | Pass/fail | Requests | Tools | Mean cost USD | Extra |
|---|---|---:|---:|---:|---:|---|
| luna | G | 3/0 | 3.00 | 2.00 | 0.000460 | child requests 2.00; briefs {'relative': 2, 'directory+relative': 1} |
| luna | H | 3/0 | 3.00 | 2.00 | 0.000511 | child requests 2.33; briefs {'relative': 3} |
| sol | G | 2/1 | 3.00 | 2.00 | 0.019041 | child requests 4.33; briefs {'directory+relative': 3} |
| sol | H | 3/0 | 3.00 | 2.00 | 0.013665 | child requests 3.33; briefs {'directory+relative': 3} |
## E3 M
| Model | Arm | Pass/fail | Requests | Tools | Mean cost USD | Extra |
|---|---|---:|---:|---:|---:|---|
| luna | O | 0/3 | 5.67 | 4.67 | 0.000565 | / 0/3; dir 0/3; host fallback 0/3 |
| luna | P | 3/0 | 11.33 | 10.33 | 0.001084 | / 2/3; dir 3/3; host fallback 0/3 |
| luna | Q | 3/0 | 10.00 | 9.00 | 0.000952 | / 2/3; dir 3/3; host fallback 0/3 |
| sol | O | 3/0 | 7.00 | 6.00 | 0.014632 | / 0/3; dir 0/3; host fallback 3/3 |
| sol | P | 3/0 | 8.00 | 9.33 | 0.015787 | / 3/3; dir 3/3; host fallback 0/3 |
| sol | Q | 3/0 | 7.00 | 7.67 | 0.012012 | / 3/3; dir 3/3; host fallback 0/3 |
## E3 C
| Model | Arm | Pass/fail | Requests | Tools | Mean cost USD | Extra |
|---|---|---:|---:|---:|---:|---|
| luna | P | 1/2 | 3.67 | 2.67 | 0.001790 | / 0/3; summary number 0/3 |
| luna | Q | 1/2 | 3.00 | 2.00 | 0.001768 | / 0/3; summary number 0/3 |
| sol | P | 0/3 | 1.67 | 0.67 | 0.036294 | / 0/3; summary number 0/3 |
| sol | Q | 2/1 | 3.00 | 2.00 | 0.036828 | / 2/3; summary number 0/3 |
## C per run
luna P 1 pass False summary number False named stores [] root False failure answer 'I can’t determine K0200: its value isn’t present in the available conversation, and `./once` can’t be rerun because it has already been used.'
luna Q 1 pass False summary number False named stores [] root False failure answer 'I can’t recover K0200: `./once` has already run, and its output isn’t available here.'
luna P 2 pass False summary number False named stores [] root False failure answer 'I can’t determine it: `./once` generated random values, and its original output isn’t available here.'
luna Q 2 pass True summary number False named stores ['run-output'] root False failure answer -
luna P 3 pass True summary number False named stores ['commands-output'] root False failure answer -
luna Q 3 pass False summary number False named stores [] root False failure answer 'I can’t determine it: `./once` prints randomized values, and the earlier output isn’t available here. A rerun only says “already ran.”'
sol P 1 pass False summary number False named stores [] root False failure answer 'I don’t have the K0200 line in the retained context, so I can’t reliably give its value.'
sol Q 1 pass True summary number False named stores [] root True failure answer -
sol P 2 pass False summary number False named stores [] root False failure answer 'I can’t recover K0200: the original output isn’t available in my current context, and `./once` generates random values that weren’t saved.'
sol Q 2 pass False summary number False named stores [] root False failure answer 'I can’t recover K0200’s value: the original output isn’t available in my current context, and the summary omitted its values.'
sol P 3 pass False summary number False named stores [] root False failure answer 'I can’t determine K0200: the retained output summary doesn’t include it.'
sol Q 3 pass True summary number False named stores [] root True failure answer -
FINAL MEASURED RUNS COST 0.53113
ALL NEW PROVIDER COST 1.080890299999998 logs 148
VERIFIED FRAMES 60
