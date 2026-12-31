//! PROTOTYPE, not to be merged: `transform` with a `.batch` output turns every prepared ZIP named in a
//! list into its output in memory and writes one archive: a ZIP that stores the output ZIP of each record
//! as it would be alone, and `results.json` with the exit code and report each record would get alone.

use crate::property::stems;
use crate::{failure_of, scripts, transform_one, validate, Done, Fail, Transform};
use elephant_cli::diag;
use serde_json::json;
use std::cell::RefCell;
use std::io::{Cursor, Write};
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::Mutex;

// ponytail: one record after another and the whole archive in memory. `serve` runs several batches at
// once; split a batch over threads if somebody runs one large batch by hand.
pub fn transform(
    args: &Transform,
    shared: &Mutex<validate::Shared>,
    configs: (&scripts::ConfigContext, &scripts::StoreCache),
    timeout_ms: Option<u64>,
) -> Result<Done, Fail> {
    let list = std::fs::read_to_string(&args.input_zip).map_err(|error| format!("{}: {error}", args.input_zip.display()))?;
    let inputs: Vec<PathBuf> = list.lines().filter(|line| !line.is_empty()).map(PathBuf::from).collect();
    let names = stems(&inputs, &args.input_zip)?;
    let options = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let mut results = Vec::with_capacity(inputs.len());
    let mut passed = 0;
    for (input, name) in inputs.iter().zip(names) {
        let output = format!("{name}.zip");
        let kept = RefCell::new(Vec::new());
        let one = Transform { input_zip: input.clone(), output_zip: PathBuf::from(&output), ..args.clone() };
        let (result, stderr) =
            diag::capture_unwind(AssertUnwindSafe(|| transform_one(&one, shared, configs, timeout_ms, Some(&kept))));
        diag::write(&stderr);
        // A stopped process says nothing about its records.
        if let Some(signal) = crate::signal::caught() {
            return Err(format!("Transform interrupted by signal {signal}").into());
        }
        let (code, report) = match result {
            Ok(Ok(done)) => (u8::from(!done.passed), done.json),
            Ok(Err(error)) => (2, failure_of(&error)),
            Err(_) => {
                // The panic may have left a half-built schema.
                shared.lock().unwrap_or_else(|e| e.into_inner()).lexicon = crate::lexicon::Lexicon::new();
                (2, json!({ "error": "internal worker panic" }))
            }
        };
        if code == 0 {
            passed += 1;
            archive.start_file(output, options)?;
            archive.write_all(&kept.into_inner())?;
        }
        results.push(json!({ "input": input.to_string_lossy(), "exit_code": code, "report": report }));
    }
    let results = json!(results);
    archive.start_file("results.json", options)?;
    archive.write_all(results.to_string().as_bytes())?;
    let failed = |error: std::io::Error| format!("cannot write {}: {error}", args.output_zip.display());
    let mut temp = crate::temporary(&args.output_zip).map_err(failed)?;
    temp.write_all(archive.finish()?.get_ref()).map_err(failed)?;
    temp.persist(&args.output_zip).map_err(|error| failed(error.error))?;
    let text = format!(
        "Batch transform finished\n  Records:        {}\n  Outputs:        {passed}\n  Output archive: {}\n",
        inputs.len(),
        args.output_zip.display()
    );
    let json = json!({
        "command": "transform",
        "input": args.input_zip.to_string_lossy(),
        "output_zip": args.output_zip.to_string_lossy(),
        "results": results,
    });
    Ok(Done { json, text, passed: passed == inputs.len() })
}
