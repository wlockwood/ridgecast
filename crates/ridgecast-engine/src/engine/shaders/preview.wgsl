// Additional packed planes after the ordinary radial ABI:
// four cut lengths, one (canopy ASL, vertical dB/m) pair per ray sample,
// then four gain queries per output. Angles are prepared geodesically.
fn fraction_below(a:f32,b:f32)->f32 {
    if a<=0.0 && b<=0.0 {return 1.0;}
    if a>0.0 && b>0.0 {return 0.0;}
    return abs(min(a,b))/max(abs(a-b),1.0e-20);
}
fn foliage(a:vec2<f32>,b:vec2<f32>)->f32 {
    return max(0.0,fraction_below(a.y,b.y)-fraction_below(a.x,b.x));
}
fn immersion(agl:f32,rate:f32)->f32 {
    return 18.0*(1.0-exp(-rate*max(-agl,0.0)/18.0));
}
fn combined_loss(base:u32,canopy:u32,last:u32,step:f32,tx:f32,rx:f32,bare:f32)->f32 {
    let rates=canopy+params.points_per_profile;
    var near=vec2<f32>(tx-profiles[base],tx-profiles[canopy]);
    var rate=profiles[rates];
    var linear=0.0;
    // Integrate only the fraction of each segment between ground and
    // canopy. Split changes of land-cover class at segment midpoints.
    for(var j=1u;j<=last;j++){
        let line=mix(tx,rx,f32(j)/f32(last));
        let far=vec2<f32>(line-profiles[base+j],line-profiles[canopy+j]);
        let next=profiles[rates+j];
        if rate==next {
            linear+=rate*foliage(near,far);
        }else{
            let mid=(near+far)*0.5;
            linear+=0.5*(rate*foliage(near,mid)+next*foliage(mid,far));
        }
        near=far;
        rate=next;
    }
    if linear<=0.0{return bare;}
    let through=bare+30.0*(1.0-exp(-linear*0.1*step/30.0));
    let h1=tx-profiles[canopy];
    let h2=rx-profiles[canopy+last];
    let top1=profiles[canopy]+max(1.0,h1);
    let top2=profiles[canopy+last]+max(1.0,h2);
    let over=compute_path_loss(canopy,last,step,top1,top2,max(h1,1.0),max(h2,1.0))
        + immersion(h1,profiles[rates])+immersion(h2,profiles[rates+last]);
    // Combine in linear power, with bare ground as the lower loss bound.
    let mix_loss=min(through,over)-10.0*log10(1.0+pow(10.0,-abs(through-over)/10.0));
    return max(bare,mix_loss);
}
@compute @workgroup_size(64)
fn preview_main(@builtin(global_invocation_id) id:vec3<u32>){
    let cap=params.points_per_profile;
    let rings=cap-1u;
    let count=params.num_profiles*rings;
    if id.x>=count{return;}
    let ray=id.x/rings;
    let last=id.x%rings+1u;
    let stride=2u*cap+2u;
    let start=ray*stride;
    let base=start+2u;
    let step=profiles[start];
    if last>=u32(profiles[start+1u]) || step<=0.0{
        results[id.x]=0.0;
        results[count+id.x]=0.0;
        return;
    }
    let tx=profiles[base]-profiles[base+cap]+params.tx_height_m;
    let rx=profiles[base+last]-profiles[base+cap+last]+params.rx_height_m;
    let bare=compute_path_loss(base,last,step,tx,rx,params.tx_height_m,params.rx_height_m);
    let header=params.num_profiles*stride;
    let canopy=header+4u+ray*cap*2u;
    var loss=bare;
    if params.has_surface!=0u{loss=combined_loss(base,canopy,last,step,tx,rx,bare);}
    results[id.x]=loss;
    let query=header+4u+params.has_surface*params.num_profiles*cap*2u+4u*id.x;
    var gain=0.0;
    for(var k=0u;k<4u;k++){
        gain+=offset(k,profiles[query+k],u32(profiles[header+k]));
    }
    results[count+id.x]=gain;
}
