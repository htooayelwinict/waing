//! Sheets v4. All ranges come from the chosen workbook's own tab metadata.
//! Upsert is a read followed by at most two writes, never an atomic operation.
use super::{Workspace, Error, Result, encode, id, rows};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

const ROOT: &str = "/v4/spreadsheets";

fn parameter<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query.split('&').filter_map(|pair| pair.split_once('='))
        .find_map(|(k,v)| (k==key).then_some(v))
}

fn target(reference: &str) -> Result<(&str,Option<&str>)> {
    let s = reference.trim();
    if id(s) && s.len()>=19 { return Ok((s,None)); }
    let (host,path) = s.strip_prefix("https://").and_then(|v| v.split_once('/')).ok_or(Error::Invalid)?;
    if !matches!(host,"docs.google.com"|"drive.google.com"|"sheets.google.com") {
        return Err(Error::Invalid);
    }
    let (rest,fragment) = path.split_once('#').unwrap_or((path,""));
    let (route,query) = rest.split_once('?').unwrap_or((rest,""));
    // Do not silently choose the first tab when an encoded parameter could name another one.
    if [fragment,query].iter().any(|s| s.split('&').any(|p| p.split('=').next().unwrap_or("").contains('%'))) {
        return Err(Error::Invalid);
    }
    let gid = parameter(fragment,"gid").or_else(|| parameter(query,"gid"));
    let mut segments = route.split('/');
    let key = match segments.next() {
        Some("spreadsheets"|"file"|"document"|"presentation"|"drawings"|"forms") => {
            let mut section = segments.next();
            if section==Some("u") {
                segments.next().filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                    .ok_or(Error::Invalid)?;
                section = segments.next();
            }
            if section!=Some("d") { return Err(Error::Invalid); }
            segments.next()
        }
        _ => parameter(query,"id"),
    }.filter(|s| id(s)).ok_or(Error::Invalid)?;
    Ok((key,gid))
}

fn quote(tab: &str) -> String { format!("'{}'",tab.replace("'", "''")) }
fn segment(s: &str) -> String { encode(s).replace('+',"%20") }

fn column(s: &str) -> Option<usize> {
    if !(1..=3).contains(&s.len()) || !s.bytes().all(|b| b.is_ascii_alphabetic()) { return None; }
    Some(s.bytes().fold(0,|v,b| 26*v + usize::from(b.to_ascii_uppercase()-b'A'+1)))
}

fn letters(mut col: usize) -> String {
    let mut out = String::new();
    while col>0 {
        col -= 1;
        out.insert(0,(b'A'+(col%26) as u8) as char);
        col /= 26;
    }
    out
}

fn a1(s: &str) -> bool {
    s.len()<=30 && s.bytes().any(|b|b.is_ascii_alphanumeric()) && s.matches(':').count()<=1 &&
        s.split(':').all(|part| {
            let n = part.bytes().take_while(u8::is_ascii_alphabetic).count();
            n<=3 && part[n..].bytes().all(|b| b.is_ascii_digit())
        })
}

fn as_text(cell: &Value) -> String {
    match cell {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Number(n) if n.is_f64() => n.as_f64().unwrap_or_default().to_string(),
        _ => cell.to_string(),
    }
}

fn decimal(s: &str) -> bool {
    let raw = s.strip_prefix(['+','-']).unwrap_or(s);
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    raw.split_once('.').map_or_else(||digits(raw),|(a,b)|digits(a) && digits(b))
}

fn input(row: &Value, formulas: bool) -> Result<Value> {
    let mut out = row.as_array().filter(|r| r.len()<=1000).ok_or(Error::Invalid)?.clone();
    for cell in &mut out {
        if cell.is_array() || cell.is_object() { return Err(Error::Invalid); }
        if let Some(s) = cell.as_str() {
            if s.encode_utf16().count()>50_000 { return Err(Error::Invalid); }
            if !formulas && s.starts_with(['=','+','-','@']) && !decimal(s) {
                *cell = Value::String(format!("'{s}"));
            }
        }
    }
    Ok(Value::Array(out))
}

struct Book<'a> {
    api: &'a dyn Workspace,
    root: String,
    result: Value,
    tabs: Vec<Value>,
    gids: Vec<Option<u64>>,
}

impl<'a> Book<'a> {
    fn open(api: &'a dyn Workspace, account: &str, expected: Option<&str>, sheet: &Value) -> Result<Self> {
        let key = sheet["spreadsheetId"].as_str().filter(|s|id(s)).ok_or(Error::Malformed)?;
        if expected.is_some_and(|s|s!=key) { return Err(Error::Malformed); }
        let title = sheet["properties"]["title"].as_str().ok_or(Error::Malformed)?;
        let link = sheet["spreadsheetUrl"].as_str().filter(|s|target(s).is_ok_and(|(k,_)|k==key))
            .map(String::from).unwrap_or_else(||format!("https://docs.google.com/spreadsheets/d/{key}/edit"));
        let mut tabs = Vec::new();
        let mut gids = Vec::new();
        for entry in rows(sheet,"sheets")? {
            let prop = &entry["properties"];
            let name = prop["title"].as_str().ok_or(Error::Malformed)?;
            let grid = &prop["gridProperties"];
            tabs.push(json!({"title":name,"rows":grid["rowCount"].as_u64().unwrap_or(0),
                "columns":grid["columnCount"].as_u64().unwrap_or(0)}));
            gids.push(prop["sheetId"].as_u64());
        }
        Ok(Self { api,root:format!("{ROOT}/{key}"),tabs,gids,
            result:json!({"account":account,"id":key,"title":title,"link":link}) })
    }

    fn load(api: &'a dyn Workspace, account: &str, key: &str) -> Result<Self> {
        let fields = encode("spreadsheetId,spreadsheetUrl,properties.title,sheets.properties(sheetId,title,gridProperties(rowCount,columnCount))");
        let sheet = api.request("sheets","GET",&format!("{ROOT}/{key}?fields={fields}"),None)?;
        Self::open(api,account,Some(key),&sheet)
    }

    fn tab(&self, wanted: Option<&str>, gid: Option<&str>) -> Result<String> {
        let index = if let Some(name) = wanted {
            self.tabs.iter().position(|v| v["title"]==name).or_else(||
                self.tabs.iter().position(|v| v["title"].as_str().is_some_and(|s|s.to_lowercase()==name.to_lowercase())))
        } else if let Some(gid) = gid {
            self.gids.iter().position(|n| n.is_some_and(|n| n.to_string()==gid))
        } else { Some(0) };
        index.and_then(|i|self.tabs.get(i)).and_then(|v|v["title"].as_str()).map(quote).ok_or(Error::Missing)
    }

    fn written(mut self, done: String, ranges: Vec<String>) -> Value {
        self.result["done"]=json!(done);
        self.result["ranges"]=json!(ranges);
        self.result
    }

    fn values(&self, range: &str) -> Result<Table> {
        let data = self.api.request("sheets","GET",&format!("{}/values/{}",self.root,segment(range)),None)?;
        Table::parse(&data)
    }

    fn append(&self, tab: &str, values: &[Value]) -> Result<String> {
        let range = segment(&format!("{tab}!A1"));
        let path = format!("{}/values/{range}:append?valueInputOption=USER_ENTERED&insertDataOption=INSERT_ROWS",self.root);
        let body = json!({"majorDimension":"ROWS","values":values});
        let answer = self.api.request("sheets","POST",&path,Some(&body))?;
        if !answer.is_object() { return Err(Error::Malformed); }
        Ok(answer["updates"]["updatedRange"].as_str().unwrap_or(tab).to_owned())
    }

    fn upsert(self, tab: &str, key: &str, values: &[Value], formulas: bool) -> Result<Value> {
        let current = self.values(tab)?;
        let header = current.values.first().map(Vec::as_slice).unwrap_or_default();
        let column_index = header.iter().position(|s|s.trim().to_lowercase()==key.trim().to_lowercase())
            .or_else(||column(key.trim())?.checked_sub(current.col)).ok_or(Error::Invalid)?;
        let mut lookup = HashMap::new();
        for (i,line) in current.values.iter().enumerate().skip(1) {
            if let Some(value) = line.get(column_index) { lookup.entry(value.trim()).or_insert(i); }
        }
        let mut seen = HashSet::new();
        let mut additions = Vec::new();
        let mut updates = Vec::new();
        let mut ranges = Vec::new();
        for (i,row) in values.iter().enumerate() {
            let cells = row.as_array().ok_or(Error::Invalid)?;
            if i==0 && !header.is_empty() && cells.len()==header.len() &&
                cells.iter().zip(header).all(|(a,b)|as_text(a).trim()==b.trim()) { continue; }
            let raw = as_text(cells.get(column_index).ok_or(Error::Invalid)?);
            let value = raw.strip_prefix('\'').unwrap_or(&raw).trim();
            if value.is_empty() || !seen.insert(value.to_owned()) { return Err(Error::Invalid); }
            let prepared = input(row,formulas)?;
            if let Some(&at) = lookup.get(value) {
                let range = format!("{tab}!{}{}",letters(current.col),current.row+at);
                updates.push(json!({"range":range,"values":[prepared]}));
                ranges.push(range);
            } else { additions.push(prepared); }
        }
        // Validate the entire set before the first write. Do not replay a
        // successful batch if the following append has an unknown outcome.
        if !updates.is_empty() {
            let body = json!({"valueInputOption":"USER_ENTERED","data":updates});
            let result = self.api.request("sheets","POST",&format!("{}/values:batchUpdate",self.root),Some(&body))?;
            if !result.is_object() { return Err(Error::Malformed); }
        }
        if !additions.is_empty() { ranges.push(self.append(tab,&additions)?); }
        Ok(self.written(format!("Updated {}, added {}",updates.len(),additions.len()),ranges))
    }
}

struct Table {
    range: String,
    row: usize,
    col: usize,
    values: Vec<Vec<String>>,
}

impl Table {
    fn parse(data: &Value) -> Result<Self> {
        let range = data["range"].as_str().ok_or(Error::Malformed)?;
        let cells = range.rsplit('!').next().ok_or(Error::Malformed)?;
        if !a1(cells) { return Err(Error::Malformed); }
        let first = cells.split(':').next().unwrap_or_default();
        let n = first.bytes().take_while(u8::is_ascii_alphabetic).count();
        let col = column(&first[..n]).unwrap_or(1);
        let row = if n==first.len() { 1 } else {
            first[n..].parse::<usize>().ok().filter(|r| (1..=10_000_000).contains(r)).ok_or(Error::Malformed)?
        };
        let values = rows(data,"values")?.iter().map(|r| {
            Ok(r.as_array().ok_or(Error::Malformed)?.iter().map(as_text).collect::<Vec<_>>())
        }).collect::<Result<Vec<_>>>()?;
        Ok(Self { range:range.to_owned(),row,col,values })
    }

    fn page(self, mut book: Book<'_>) -> Value {
        let mut used = 0;
        let mut kept = 0;
        for line in &self.values {
            used += 8 + line.iter().map(|cell|cell.encode_utf16().count()+3).sum::<usize>();
            if used>18_000 && kept>0 { break; }
            kept += 1;
        }
        let out = &mut book.result;
        out["tabs"]=Value::Array(book.tabs);
        out["range"]=json!(self.range);
        out["values"]=json!(&self.values[..kept]);
        out["origin"]=json!({"row":self.row,"column":self.col});
        if kept<self.values.len() {
            let cells = self.range.rsplit('!').next().unwrap_or_default();
            let end = cells.split_once(':').map(|(_,s)|s).unwrap_or_default();
            let last = if end.starts_with(|c: char| c.is_ascii_alphabetic()) {
                end.to_owned()
            } else {
                let width = self.values.iter().map(Vec::len).max().unwrap_or(1).max(1);
                format!("{}{end}",letters(self.col+width-1))
            };
            out["nextRange"]=json!(format!("{}{}:{last}",letters(self.col),self.row+kept));
        }
        book.result
    }
}

/// Drive's spreadsheet text reader needs all tabs in workbook order.
pub fn read_all_tabs(api: &dyn Workspace, account: &str, reference: &str) -> Result<Value> {
    let (key,_) = target(reference)?;
    let book = Book::load(api,account,key)?;
    let ranges = book.tabs.iter().map(|tab| {
        let title = tab["title"].as_str().ok_or(Error::Malformed)?;
        Ok(format!("ranges={}",encode(&quote(title))))
    }).collect::<Result<Vec<_>>>()?;
    if ranges.is_empty() { return Err(Error::Missing); }
    let path = format!("{}/values:batchGet?{}",book.root,ranges.join("&"));
    let answer = api.request("sheets","GET",&path,None)?;
    let data = rows(&answer,"valueRanges")?;
    if data.len()!=book.tabs.len() { return Err(Error::Malformed); }
    let mut tabs = Vec::new();
    for (range,tab) in data.iter().zip(&book.tabs) {
        let t = Table::parse(range)?;
        tabs.push(json!({"title":tab["title"],"range":t.range,"values":t.values}));
    }
    Ok(json!({"title":book.result["title"],"tabs":tabs}))
}

/// The caller binds the account and obtains permission for the exact request
/// before dispatch. All writes stay on the Sheets service.
pub fn run(api: &dyn Workspace, account: &str, action: &str, p: &Value) -> Result<Value> {
    if account.is_empty() || !p.is_object() { return Err(Error::Invalid); }
    let required = |name: &str| p[name].as_str().filter(|s|!s.trim().is_empty()).ok_or(Error::Invalid);
    match action {
        "google.sheets.create" => {
            let body = json!({"properties":{"title":required("title")?}});
            let answer = api.request("sheets","POST",ROOT,Some(&body))?;
            return Ok(Book::open(api,account,None,&answer)?.written("Created".into(),Vec::new()));
        }
        "google.sheets.read" | "google.sheets.write" | "google.sheets.append" | "google.sheets.upsert" => {}
        _ => return Err(Error::Invalid),
    }
    let (key,gid) = target(required("ref")?)?;
    let book = Book::load(api,account,key)?;
    let wanted = p.get("tab").map(|_|required("tab")).transpose()?;
    let tab = book.tab(wanted,gid)?;
    let range = match p.get("range") {
        Some(v) => {
            let cells = v.as_str().map(str::trim).filter(|s|a1(s)).ok_or(Error::Invalid)?;
            format!("{tab}!{cells}")
        }
        None if action=="google.sheets.write" => return Err(Error::Invalid),
        None => tab.clone(),
    };
    if action=="google.sheets.read" {
        return Ok(book.values(&range)?.page(book));
    }
    let values = p["values"].as_array().filter(|v|(1..=20_000).contains(&v.len())).ok_or(Error::Invalid)?;
    let formulas = p["formulas"]==true;
    if action=="google.sheets.upsert" {
        return book.upsert(&tab,required("key")?,values,formulas);
    }
    let prepared = values.iter().map(|row|input(row,formulas)).collect::<Result<Vec<_>>>()?;
    let (verb,updated) = if action=="google.sheets.append" {
        ("Added",book.append(&tab,&prepared)?)
    } else {
        let path = format!("{}/values/{}?valueInputOption=USER_ENTERED",book.root,segment(&range));
        let body = json!({"range":range,"majorDimension":"ROWS","values":prepared});
        let answer = api.request("sheets","PUT",&path,Some(&body))?;
        if !answer.is_object() { return Err(Error::Malformed); }
        ("Wrote",answer["updatedRange"].as_str().unwrap_or(&range).to_owned())
    };
    let suffix = if values.len()==1 { "" } else { "s" };
    Ok(book.written(format!("{verb} {} row{suffix}",values.len()),vec![updated]))
}
