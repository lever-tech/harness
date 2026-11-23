# python3 txt.py NAME... : the text of shot NAME.html, a row a line, framed.
import re, html, sys
for n in sys.argv[1:]:
    s = open(f'/tmp/lhs.FdBk/shot/{n}.html').read()
    rows = re.findall(r'<div style="height:18px;white-space:pre">(.*?)</div>', s, re.S)
    print(n)
    for r in rows:
        print('|' + html.unescape(re.sub(r'<[^>]+>', '', r)) + '|')
